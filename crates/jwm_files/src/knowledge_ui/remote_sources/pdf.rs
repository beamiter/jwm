//! Page navigation over a complete, verified remote PDF snapshot.

use super::{verify_route, within};
use crate::{knowledge_ui::scroll, remote_location::RemoteLocation, remote_ssh};
use gtk4::{self as gtk, gdk, gio, glib, prelude::*};
use jwm_file_core::{Cancellation, ImagePreview, PreviewFormat, PreviewSize, decode_preview_image};
use std::{
    cell::{Cell, RefCell},
    fs::File,
    io::{self, Write},
    os::fd::{AsRawFd, FromRawFd},
    rc::Rc,
    sync::Arc,
    time::Duration,
};

const MAX_PDF_BYTES: usize = 64 * 1024 * 1024;
const READ_TIMEOUT: Duration = Duration::from_secs(90);

pub(super) struct Pane {
    page: gtk::Box,
    picture: gtk::Picture,
    previous: gtk::Button,
    next: gtk::Button,
    number: gtk::SpinButton,
    total: gtk::Label,
    zoom: gtk::ComboBoxText,
    cancel_button: gtk::Button,
    copy: gtk::Button,
    status: gtk::Label,
    document: RefCell<Option<Arc<jwm_pdf::PdfDocument>>>,
    text: RefCell<String>,
    epoch: Cell<u64>,
    render_epoch: Cell<u64>,
    reading: RefCell<Option<gio::Cancellable>>,
    rendering: RefCell<Option<Cancellation>>,
    updating: Cell<bool>,
}

impl Pane {
    pub(super) fn new() -> Rc<Self> {
        let page = gtk::Box::new(gtk::Orientation::Vertical, 8);
        page.set_widget_name("jwm-knowledge-remote-pdf");
        page.set_vexpand(true);
        let previous = gtk::Button::from_icon_name("go-previous-symbolic");
        previous.set_widget_name("jwm-knowledge-remote-pdf-previous");
        previous.set_tooltip_text(Some("上一页 PDF"));
        let next = gtk::Button::from_icon_name("go-next-symbolic");
        next.set_widget_name("jwm-knowledge-remote-pdf-next");
        next.set_tooltip_text(Some("下一页 PDF"));
        let number = gtk::SpinButton::with_range(1.0, 1.0, 1.0);
        number.set_widget_name("jwm-knowledge-remote-pdf-page");
        number.set_width_chars(4);
        crate::browser_chrome::accessible_text(&number, "PDF 页码", None);
        let total = gtk::Label::new(Some("/ 0"));
        total.set_hexpand(true);
        total.set_xalign(0.0);
        let zoom = gtk::ComboBoxText::new();
        zoom.set_widget_name("jwm-knowledge-remote-pdf-zoom");
        for (id, label) in [("800", "适应窗口"), ("1200", "清晰"), ("1800", "放大")] {
            zoom.append(Some(id), label);
        }
        zoom.set_active_id(Some("1200"));
        let copy = gtk::Button::from_icon_name("edit-copy-symbolic");
        copy.set_widget_name("jwm-knowledge-remote-pdf-copy-text");
        copy.set_tooltip_text(Some("复制当前页文字"));
        let cancel_button = gtk::Button::with_label("取消读取");
        cancel_button.set_widget_name("jwm-knowledge-remote-pdf-cancel");
        let toolbar = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        for child in [
            previous.upcast_ref::<gtk::Widget>(),
            number.upcast_ref(),
            total.upcast_ref(),
            next.upcast_ref(),
            zoom.upcast_ref(),
            copy.upcast_ref(),
            cancel_button.upcast_ref(),
        ] {
            toolbar.append(child);
        }
        page.append(&toolbar);
        let picture = gtk::Picture::builder()
            .can_shrink(true)
            .hexpand(true)
            .vexpand(true)
            .alternative_text("远程 PDF 页面预览")
            .build();
        picture.set_widget_name("jwm-knowledge-remote-pdf-image");
        page.append(&scroll(&picture));
        let status = gtk::Label::builder()
            .xalign(0.0)
            .wrap(true)
            .wrap_mode(gtk::pango::WrapMode::WordChar)
            .build();
        status.set_widget_name("jwm-knowledge-remote-pdf-status");
        status.add_css_class("dim-label");
        page.append(&status);
        let pane = Rc::new(Self {
            page,
            picture,
            previous,
            next,
            number,
            total,
            zoom,
            cancel_button,
            copy,
            status,
            document: RefCell::default(),
            text: RefCell::default(),
            epoch: Cell::default(),
            render_epoch: Cell::default(),
            reading: RefCell::default(),
            rendering: RefCell::default(),
            updating: Cell::default(),
        });
        for (button, forward) in [(&pane.previous, false), (&pane.next, true)] {
            let weak = Rc::downgrade(&pane);
            button.connect_clicked(move |_| {
                if let Some(pane) = weak.upgrade() {
                    let number = pane.number.value_as_int();
                    pane.number
                        .set_value(f64::from(if forward { number + 1 } else { number - 1 }));
                }
            });
        }
        let weak = Rc::downgrade(&pane);
        pane.number.connect_value_changed(move |_| {
            if let Some(pane) = weak.upgrade().filter(|pane| !pane.updating.get()) {
                pane.render();
            }
        });
        let weak = Rc::downgrade(&pane);
        pane.zoom.connect_changed(move |_| {
            if let Some(pane) = weak.upgrade().filter(|pane| !pane.updating.get()) {
                pane.render();
            }
        });
        let weak = Rc::downgrade(&pane);
        pane.cancel_button.connect_clicked(move |_| {
            if let Some(pane) = weak.upgrade() {
                pane.clear();
                pane.status.set_text("已取消远程 PDF 读取。");
            }
        });
        let weak = Rc::downgrade(&pane);
        pane.copy.connect_clicked(move |button| {
            if let Some(pane) = weak.upgrade() {
                button.clipboard().set_text(&pane.text.borrow());
            }
        });
        pane.clear();
        pane
    }

    pub(super) fn widget(&self) -> &gtk::Box {
        &self.page
    }

    pub(super) fn clear(&self) {
        if let Some(cancel) = self.reading.take() {
            cancel.cancel();
        }
        self.cancel_render();
        self.epoch.set(self.epoch.get().wrapping_add(1));
        self.document.take();
        self.text.borrow_mut().clear();
        self.picture.set_paintable(None::<&gdk::Paintable>);
        self.total.set_text("/ 0");
        self.controls(false);
        self.status.set_text("");
    }

    fn cancel_render(&self) {
        if let Some(cancel) = self.rendering.take() {
            cancel.cancel();
        }
        self.render_epoch
            .set(self.render_epoch.get().wrapping_add(1));
    }

    fn controls(&self, ready: bool) {
        self.number.set_sensitive(ready);
        self.zoom.set_sensitive(ready);
        self.copy.set_sensitive(
            ready && self.rendering.borrow().is_none() && !self.text.borrow().is_empty(),
        );
        let count = self
            .document
            .borrow()
            .as_ref()
            .map_or(0, |document| document.page_count());
        let number = self.number.value_as_int() as u32;
        self.previous.set_sensitive(ready && number > 1);
        self.next.set_sensitive(ready && number < count);
        self.cancel_button
            .set_sensitive(self.reading.borrow().is_some() || self.rendering.borrow().is_some());
    }

    pub(super) fn open(self: &Rc<Self>, root: RemoteLocation, target: RemoteLocation) {
        self.clear();
        if !within(&root, &target) {
            self.status.set_text("此 PDF 不在当前远程来源中。");
            return;
        }
        self.status
            .set_text("正在读取远程 PDF 完整快照（最多 64 MiB）…");
        let epoch = self.epoch.get();
        let cancel = gio::Cancellable::new();
        self.reading.replace(Some(cancel.clone()));
        self.controls(false);
        let weak = Rc::downgrade(self);
        glib::spawn_future_local(async move {
            let result = match glib::future_with_timeout(
                READ_TIMEOUT,
                load(&root, &target, &cancel),
            )
            .await
            {
                Ok(result) => result,
                Err(_) => {
                    cancel.cancel();
                    Err("远程 PDF 读取超时，请重新选择文件后重试。".into())
                }
            };
            let Some(pane) = weak.upgrade().filter(|pane| pane.epoch.get() == epoch) else {
                return;
            };
            pane.reading.take();
            match result {
                Ok(document) => {
                    let count = document.page_count();
                    pane.document.replace(Some(Arc::new(document)));
                    pane.updating.set(true);
                    pane.number.set_range(1.0, f64::from(count));
                    pane.number.set_value(1.0);
                    pane.updating.set(false);
                    pane.total.set_text(&format!("/ {count}"));
                    pane.render();
                }
                Err(error) => {
                    pane.status.set_text(&format!("无法预览远程 PDF。{error}"));
                    pane.controls(false);
                }
            }
        });
    }

    fn render(self: &Rc<Self>) {
        let Some(document) = self.document.borrow().clone() else {
            return;
        };
        self.cancel_render();
        let page = self.number.value_as_int().max(1) as u32;
        let dimension = self
            .zoom
            .active_id()
            .and_then(|value| value.parse::<u32>().ok())
            .unwrap_or(1200);
        let cancel = Cancellation::default();
        self.rendering.replace(Some(cancel.clone()));
        let epoch = self.render_epoch.get();
        self.status.set_text(&format!("正在渲染第 {page} 页…"));
        self.controls(true);
        let weak = Rc::downgrade(self);
        glib::spawn_future_local(async move {
            let result =
                gio::spawn_blocking(move || render(&document, page, dimension, &cancel)).await;
            let Some(pane) = weak
                .upgrade()
                .filter(|pane| pane.render_epoch.get() == epoch)
            else {
                return;
            };
            pane.rendering.take();
            match result {
                Ok(Ok((image, text))) => {
                    let texture = gdk::MemoryTexture::new(
                        image.width as i32,
                        image.height as i32,
                        gdk::MemoryFormat::R8g8b8a8,
                        &glib::Bytes::from_owned(image.rgba),
                        image.width as usize * 4,
                    );
                    pane.picture.set_paintable(Some(&texture));
                    pane.text.replace(text);
                    pane.status
                        .set_text(&format!("第 {page} 页 · 已验证的远程 PDF 快照"));
                    pane.controls(true);
                }
                Ok(Err(error)) => {
                    pane.picture.set_paintable(None::<&gdk::Paintable>);
                    pane.status.set_text(&format!("无法显示 PDF 页。{error}"));
                    pane.controls(true);
                }
                Err(_) => {
                    pane.status.set_text("无法渲染 PDF 页面。");
                    pane.controls(true);
                }
            }
        });
    }
}

impl Drop for Pane {
    fn drop(&mut self) {
        self.clear();
    }
}

async fn load(
    root: &RemoteLocation,
    target: &RemoteLocation,
    cancel: &gio::Cancellable,
) -> Result<jwm_pdf::PdfDocument, String> {
    if !within(root, target) {
        return Err("PDF 地址不在远程来源中。".into());
    }
    let parent = target.parent().ok_or("PDF 地址没有所在目录。")?;
    verify_route(&parent, cancel).await?;
    let bytes = remote_ssh::read_document(&target.uri(), MAX_PDF_BYTES, cancel).await?;
    verify_route(&parent, cancel).await?;
    if bytes.len() > MAX_PDF_BYTES {
        return Err("远程 PDF 超过 64 MiB 预览上限，可通过 Files 下载打开。".into());
    }
    let cancel = cancel.clone();
    gio::spawn_blocking(move || {
        if cancel.is_cancelled() {
            return Err("已取消远程 PDF 读取。".into());
        }
        let input = snapshot(&bytes).map_err(|error| error.to_string())?;
        jwm_pdf::PdfDocument::open(input, &|| cancel.is_cancelled())
            .map_err(|error| error.to_string())
    })
    .await
    .map_err(|_| "无法准备远程 PDF 快照。".to_owned())?
}

fn snapshot(bytes: &[u8]) -> io::Result<File> {
    let fd = unsafe {
        libc::memfd_create(
            c"jwm-knowledge-remote-pdf".as_ptr(),
            libc::MFD_CLOEXEC | libc::MFD_ALLOW_SEALING,
        )
    };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    let mut writer = unsafe { File::from_raw_fd(fd) };
    writer.write_all(bytes)?;
    let seals = libc::F_SEAL_WRITE | libc::F_SEAL_GROW | libc::F_SEAL_SHRINK | libc::F_SEAL_SEAL;
    if unsafe { libc::fcntl(writer.as_raw_fd(), libc::F_ADD_SEALS, seals) } < 0 {
        return Err(io::Error::last_os_error());
    }
    File::open(format!("/proc/self/fd/{}", writer.as_raw_fd()))
}

fn render(
    document: &jwm_pdf::PdfDocument,
    page: u32,
    dimension: u32,
    cancel: &Cancellation,
) -> Result<(ImagePreview, String), String> {
    let rendered = document
        .render_page(page, dimension, &|| cancel.check().is_err())
        .map_err(|error| error.to_string())?;
    let image = decode_preview_image(
        &rendered.png,
        PreviewFormat::Png,
        PreviewSize::Original,
        cancel,
    )
    .map_err(|error| error.to_string())?
    .image;
    let text = document
        .extract_page(page, &|| cancel.check().is_err())
        .map_err(|error| error.to_string())?
        .text;
    document.verify().map_err(|error| error.to_string())?;
    Ok((image, text))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Read;

    #[test]
    fn anonymous_pdf_snapshot_is_readonly_and_sealed() {
        let mut input = snapshot(b"%PDF bounded remote snapshot").unwrap();
        let flags = unsafe { libc::fcntl(input.as_raw_fd(), libc::F_GETFL) };
        assert_eq!(flags & libc::O_ACCMODE, libc::O_RDONLY);
        let seals = unsafe { libc::fcntl(input.as_raw_fd(), libc::F_GET_SEALS) };
        assert_ne!(seals & libc::F_SEAL_WRITE, 0);
        let mut bytes = Vec::new();
        input.read_to_end(&mut bytes).unwrap();
        assert_eq!(bytes, b"%PDF bounded remote snapshot");
    }

    #[test]
    #[ignore = "requires the private loopback SFTP fixture with multipage.pdf and isolated GTK display"]
    fn native_remote_pdf_reads_and_navigates_complete_snapshot() {
        let root = super::super::parse_root(&std::env::var("JWM_KNOWLEDGE_SFTP_FIXTURE").unwrap())
            .unwrap();
        assert!(
            matches!(&root,RemoteLocation::Sftp{server,path}if server.contains("@127.0.0.1:")&&path.starts_with("/tmp"))
        );
        gtk::init().unwrap();
        let app = gtk::Application::builder()
            .application_id("org.jwm.Files.RemotePdfFixture")
            .flags(gio::ApplicationFlags::NON_UNIQUE)
            .build();
        app.register(gio::Cancellable::NONE).unwrap();
        let window = gtk::ApplicationWindow::builder()
            .application(&app)
            .default_width(800)
            .default_height(700)
            .build();
        let cancel = gio::Cancellable::new();
        glib::MainContext::default().block_on(async {
            remote_ssh::list(&root.uri(), &window, &cancel)
                .await
                .unwrap();
        });
        let pane = Pane::new();
        window.set_child(Some(pane.widget()));
        window.present();
        pane.open(
            root.clone(),
            root.child(std::ffi::OsStr::new("multipage.pdf")).unwrap(),
        );
        let wait = |check: &dyn Fn() -> bool| {
            let deadline = std::time::Instant::now() + Duration::from_secs(20);
            let context = glib::MainContext::default();
            loop {
                while context.pending() {
                    context.iteration(false);
                }
                if check() {
                    break;
                }
                assert!(
                    std::time::Instant::now() < deadline,
                    "PDF state did not advance: {}",
                    pane.status.text()
                );
                std::thread::sleep(Duration::from_millis(15));
            }
        };
        wait(&|| pane.picture.paintable().is_some() && pane.total.text() == "/ 2");
        assert!(pane.text.borrow().contains("Remote PDF page one"));
        pane.next.emit_clicked();
        wait(&|| {
            pane.number.value_as_int() == 2 && pane.text.borrow().contains("Remote PDF page two")
        });
        assert!(!pane.next.is_sensitive());
        pane.previous.emit_clicked();
        wait(&|| {
            pane.number.value_as_int() == 1 && pane.text.borrow().contains("Remote PDF page one")
        });
        pane.clear();
        assert!(pane.document.borrow().is_none());
        assert!(pane.picture.paintable().is_none());
        window.close();
    }
}

//! Seekable inline playback over one verified SFTP input.

use super::{RemoteLocation, remote_ssh};
use crate::knowledge_ui::media_stream::Stream;
use gtk4::{self as gtk, gio, glib, prelude::*};
use std::{
    cell::{Cell, RefCell},
    io::{Read, Write},
    net::{Shutdown, TcpListener, TcpStream},
    rc::Rc,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

const REQUEST_LIMIT: usize = 8192;
const CHUNK: usize = 64 * 1024;
const SOCKET_TIMEOUT: Duration = Duration::from_secs(3);

type Ready = Result<(String, u64), String>;

struct Bridge {
    cancel: gio::Cancellable,
    #[cfg(test)]
    served: Arc<AtomicU64>,
}

impl Drop for Bridge {
    fn drop(&mut self) {
        self.cancel.cancel();
    }
}

async fn start(
    target: &RemoteLocation,
    cancel: &gio::Cancellable,
) -> Result<(Bridge, String, u64), String> {
    let parent = target.parent().ok_or("远程媒体地址无效。")?;
    if let Err(error) = super::verify_route(&parent, cancel).await {
        cancel.cancel();
        return Err(error);
    }
    let listener = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0)).map_err(message)?;
    listener.set_nonblocking(true).map_err(message)?;
    let address = listener.local_addr().map_err(message)?;
    let path = format!("/{}", jwm_knowledge::markdown::new_id().map_err(message)?);
    let uri = target.uri();
    let cancelled = cancel.clone();
    let served = Arc::new(AtomicU64::new(0));
    let counter = served.clone();
    let (ready, receive) = futures_channel::oneshot::channel::<Ready>();
    let url = format!("http://{address}{path}");
    let supplied_url = url.clone();
    thread::Builder::new()
        .name("jwm-sftp-media-relay".into())
        .spawn(move || {
            let reader = match remote_ssh::MediaReader::open(&uri, &cancelled) {
                Ok(reader) => reader,
                Err(error) => {
                    let _ = ready.send(Err(error));
                    return;
                }
            };
            let size = match reader.len() {
                Ok(size) => size,
                Err(error) => {
                    let _ = ready.send(Err(error));
                    return;
                }
            };
            if ready.send(Ok((supplied_url, size))).is_err() {
                return;
            }
            while !cancelled.is_cancelled() {
                match listener.accept() {
                    Ok((mut socket, peer)) => {
                        if !peer.ip().is_loopback() {
                            continue;
                        }
                        // Bound bytes queued after a seek abandons an older
                        // HTTP request; the relay should promptly backpressure.
                        use std::os::fd::AsRawFd;
                        let send_buffer = 64 * 1024i32;
                        unsafe {
                            libc::setsockopt(
                                socket.as_raw_fd(),
                                libc::SOL_SOCKET,
                                libc::SO_SNDBUF,
                                (&send_buffer as *const i32).cast(),
                                std::mem::size_of::<i32>() as libc::socklen_t,
                            );
                        }
                        let _ = socket.set_read_timeout(Some(SOCKET_TIMEOUT));
                        let _ = socket.set_write_timeout(Some(SOCKET_TIMEOUT));
                        let shutdown = socket.try_clone().ok();
                        let handler = cancelled.connect_cancelled(move |_| {
                            if let Some(socket) = &shutdown {
                                let _ = socket.shutdown(Shutdown::Both);
                            }
                        });
                        let result = serve(
                            &mut socket,
                            &reader,
                            size,
                            &path,
                            &address.to_string(),
                            &cancelled,
                            &counter,
                        );
                        if let Some(handler) = handler {
                            cancelled.disconnect_cancelled(handler);
                        }
                        if result.is_err() && reader.verify().is_err() {
                            break;
                        }
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(25))
                    }
                    Err(_) => break,
                }
            }
            drop(listener);
        })
        .map_err(message)?;
    let ready = glib::future_with_timeout(Duration::from_secs(30), receive)
        .await
        .map_err(|_| {
            cancel.cancel();
            "打开远程媒体超时。".to_owned()
        })?
        .map_err(message)??;
    if let Err(error) = super::verify_route(&parent, cancel).await {
        cancel.cancel();
        return Err(error);
    }
    Ok((
        Bridge {
            cancel: cancel.clone(),
            #[cfg(test)]
            served,
        },
        ready.0,
        ready.1,
    ))
}

#[derive(Debug, PartialEq, Eq)]
struct Request {
    head: bool,
    range: Option<(u64, u64)>,
}

fn parse_request(header: &str, path: &str, host: &str, size: u64) -> Result<Request, u16> {
    let mut lines = header.split("\r\n");
    let request = lines.next().ok_or(400u16)?;
    let parts: Vec<_> = request.split(' ').collect();
    if parts.len() != 3 || !matches!(parts[2], "HTTP/1.0" | "HTTP/1.1") {
        return Err(400);
    }
    let head = match parts[0] {
        "GET" => false,
        "HEAD" => true,
        _ => return Err(405),
    };
    if parts[1] != path {
        return Err(404);
    }
    let mut range = None;
    let mut actual_host = None;
    for line in lines {
        if line.is_empty() {
            break;
        }
        let (name, value) = line.split_once(':').ok_or(400u16)?;
        match name.to_ascii_lowercase().as_str() {
            "host" => {
                if actual_host.replace(value.trim()).is_some() {
                    return Err(400);
                }
            }
            "origin" => return Err(403),
            "range" => {
                if range.is_some() {
                    return Err(416);
                }
                range = Some(parse_range(value.trim(), size)?);
            }
            _ => (),
        }
    }
    if actual_host != Some(host) {
        return Err(403);
    }
    Ok(Request { head, range })
}

fn parse_range(value: &str, size: u64) -> Result<(u64, u64), u16> {
    let value = value.strip_prefix("bytes=").ok_or(416u16)?;
    let (start, end) = value.split_once('-').ok_or(416u16)?;
    if size == 0 || value.contains(',') {
        return Err(416);
    }
    if start.is_empty() {
        let suffix = decimal(end)?;
        if suffix == 0 {
            return Err(416);
        }
        return Ok((size.saturating_sub(suffix), size - 1));
    }
    let start = decimal(start)?;
    let end = if end.is_empty() {
        size - 1
    } else {
        decimal(end)?.min(size - 1)
    };
    if start >= size || end < start {
        return Err(416);
    }
    Ok((start, end))
}

fn decimal(value: &str) -> Result<u64, u16> {
    if value.is_empty() || !value.bytes().all(|byte| byte.is_ascii_digit()) {
        return Err(416);
    }
    value.parse().map_err(|_| 416)
}

fn serve(
    socket: &mut TcpStream,
    reader: &remote_ssh::MediaReader,
    size: u64,
    path: &str,
    host: &str,
    cancel: &gio::Cancellable,
    served: &AtomicU64,
) -> Result<(), String> {
    let mut header = Vec::with_capacity(1024);
    let mut byte = [0; 1];
    let deadline = Instant::now() + SOCKET_TIMEOUT;
    while !header.ends_with(b"\r\n\r\n") {
        if header.len() >= REQUEST_LIMIT || cancel.is_cancelled() || Instant::now() >= deadline {
            return Err("已取消媒体读取。".into());
        }
        if socket.read(&mut byte).map_err(message)? == 0 {
            return Ok(());
        }
        header.push(byte[0]);
    }
    let parsed = std::str::from_utf8(&header)
        .map_err(|_| 400u16)
        .and_then(|header| parse_request(header, path, host, size));
    let request = match parsed {
        Ok(request) => request,
        Err(code) => {
            write!(
                socket,
                "HTTP/1.1 {code} Error\r\nContent-Length: 0\r\nConnection: close\r\n"
            )
            .map_err(message)?;
            if code == 416 {
                write!(socket, "Content-Range: bytes */{size}\r\n").map_err(message)?;
            }
            socket.write_all(b"\r\n").map_err(message)?;
            return Ok(());
        }
    };
    reader.verify()?;
    let (start, end) = request.range.unwrap_or((0, size - 1));
    let status = if request.range.is_some() {
        "206 Partial Content"
    } else {
        "200 OK"
    };
    write!(socket, "HTTP/1.1 {status}\r\nContent-Type: application/octet-stream\r\nAccept-Ranges: bytes\r\nCache-Control: no-store\r\nContent-Length: {}\r\nConnection: close\r\n", end - start + 1).map_err(message)?;
    if request.range.is_some() {
        write!(socket, "Content-Range: bytes {start}-{end}/{size}\r\n").map_err(message)?;
    }
    socket.write_all(b"\r\n").map_err(message)?;
    if request.head {
        return Ok(());
    }
    let mut offset = start;
    let mut buffer = [0; CHUNK];
    let mut verified = Instant::now();
    while offset <= end {
        if cancel.is_cancelled() {
            return Err("已取消媒体读取。".into());
        }
        if verified.elapsed() >= Duration::from_secs(2) {
            reader.verify()?;
            verified = Instant::now();
        }
        let count = usize::try_from((end - offset + 1).min(CHUNK as u64)).map_err(message)?;
        let read = reader.read_at(offset, &mut buffer[..count])?;
        if read == 0 {
            return Err("远程媒体在读取期间已改变。".into());
        }
        write_media_bytes(socket, &buffer[..read], cancel)?;
        served.fetch_add(read as u64, Ordering::Relaxed);
        offset += read as u64;
    }
    reader.verify()
}

fn write_media_bytes(
    socket: &mut TcpStream,
    bytes: &[u8],
    cancel: &gio::Cancellable,
) -> Result<(), String> {
    let mut written = 0;
    while written < bytes.len() {
        if cancel.is_cancelled() {
            return Err("已取消媒体读取。".into());
        }
        match socket.write(&bytes[written..]) {
            Ok(0) => return Err("媒体播放器已关闭连接。".into()),
            Ok(count) => written += count,
            Err(error)
                if matches!(
                    error.kind(),
                    std::io::ErrorKind::WouldBlock
                        | std::io::ErrorKind::TimedOut
                        | std::io::ErrorKind::Interrupted
                ) =>
            {
                continue;
            }
            Err(error) => return Err(message(error)),
        }
    }
    Ok(())
}

#[derive(Clone)]
struct Selection {
    space: jwm_knowledge::store::SpaceId,
    root: RemoteLocation,
    target: RemoteLocation,
    video: bool,
}

pub(super) struct Pane {
    page: gtk::Box,
    video: gtk::Video,
    icon: gtk::Image,
    controls: gtk::MediaControls,
    play: gtk::Button,
    rate: gtk::ComboBoxText,
    status: gtk::Label,
    review: Rc<crate::knowledge_ui::media_review::Pane>,
    stream: RefCell<Option<Stream>>,
    bridge: RefCell<Option<Bridge>>,
    cancel: RefCell<Option<gio::Cancellable>>,
    epoch: Cell<u64>,
    source: RefCell<Option<Selection>>,
    compatibility: RefCell<Option<crate::knowledge_ui::media_compat::Prepared>>,
    compatibility_cancel: RefCell<Option<gio::Cancellable>>,
    compatibility_attempted: Cell<bool>,
    fallback: gtk::Button,
    fallback_cancel: gtk::Button,
    fallback_status: gtk::Label,
}

impl Pane {
    pub(super) fn new() -> Rc<Self> {
        let page = gtk::Box::new(gtk::Orientation::Vertical, 8);
        page.set_widget_name("jwm-knowledge-remote-media");
        page.set_vexpand(true);
        let play = gtk::Button::with_label("播放");
        play.set_widget_name("jwm-knowledge-remote-media-play");
        play.set_sensitive(false);
        let status = gtk::Label::builder()
            .xalign(0.0)
            .hexpand(true)
            .wrap(true)
            .build();
        status.set_widget_name("jwm-knowledge-remote-media-status");
        let top = gtk::Box::new(gtk::Orientation::Horizontal, 8);
        let rate =
            crate::knowledge_ui::media_stream::rate_selector("jwm-knowledge-remote-media-rate");
        top.append(&play);
        top.append(&rate);
        top.append(&status);
        page.append(&top);
        let fallback_row = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        let fallback = gtk::Button::with_label("兼容播放 / 重试");
        fallback.set_widget_name("jwm-knowledge-remote-media-compat");
        fallback.set_sensitive(false);
        let fallback_cancel = gtk::Button::with_label("取消转换");
        fallback_cancel.set_widget_name("jwm-knowledge-remote-media-compat-cancel");
        fallback_cancel.set_visible(false);
        let fallback_status = gtk::Label::new(None);
        fallback_status.set_wrap(true);
        fallback_status.set_xalign(0.0);
        fallback_status.set_widget_name("jwm-knowledge-remote-media-compat-status");
        fallback_row.append(&fallback);
        fallback_row.append(&fallback_cancel);
        fallback_row.append(&fallback_status);
        page.append(&fallback_row);

        let video = gtk::Video::builder()
            .autoplay(false)
            .hexpand(true)
            .vexpand(true)
            .build();
        video.set_widget_name("jwm-knowledge-remote-video");
        crate::knowledge_ui::media_stream::bind_video_click(&video, &play);
        page.append(&video);
        let icon = gtk::Image::from_icon_name("audio-x-generic-symbolic");
        icon.set_pixel_size(96);
        icon.set_vexpand(true);
        icon.set_visible(false);
        page.append(&icon);
        let controls = gtk::MediaControls::new(None::<&gtk::MediaStream>);
        page.append(&controls);
        let review = crate::knowledge_ui::media_review::Pane::new();
        page.append(review.widget());
        let pane = Rc::new(Self {
            page,
            video,
            icon,
            controls,
            play,
            rate,
            status,
            review,
            stream: RefCell::default(),
            bridge: RefCell::default(),
            cancel: RefCell::default(),
            epoch: Cell::default(),
            source: RefCell::default(),
            compatibility: RefCell::default(),
            compatibility_cancel: RefCell::default(),
            compatibility_attempted: Cell::new(false),
            fallback,
            fallback_cancel,
            fallback_status,
        });
        let weak = Rc::downgrade(&pane);
        pane.fallback.connect_clicked(move |_| {
            if let Some(pane) = weak.upgrade() {
                pane.start_compatibility();
            }
        });
        let weak = Rc::downgrade(&pane);
        pane.fallback_cancel.connect_clicked(move |_| {
            if let Some(pane) = weak.upgrade() {
                pane.epoch.set(pane.epoch.get().wrapping_add(1));
                if let Some(cancel) = pane.compatibility_cancel.take() {
                    cancel.cancel();
                }
                pane.fallback.set_sensitive(pane.source.borrow().is_some());
                pane.fallback_cancel.set_visible(false);
                pane.fallback_status.set_text("已取消兼容转换，可重试。");
            }
        });
        let weak = Rc::downgrade(&pane);
        pane.play.connect_clicked(move |_| {
            if let Some(pane) = weak.upgrade()
                && let Some(stream) = pane.stream.borrow().as_ref()
            {
                if stream.is_playing() {
                    stream.pause();
                } else {
                    stream.play();
                }
            }
        });
        let weak = Rc::downgrade(&pane);
        pane.rate.connect_changed(move |choice| {
            if let Some(pane) = weak.upgrade()
                && let Some(stream) = pane.stream.borrow().as_ref()
                && let Some(rate) = choice.active_id().and_then(|rate| rate.parse().ok())
                && let Err(error) = stream.set_rate(rate)
            {
                choice.set_active_id(Some(&stream.rate().to_string()));
                pane.status.set_text(&error);
            }
        });
        let weak = Rc::downgrade(&pane);
        pane.page.connect_unmap(move |_| {
            if let Some(pane) = weak.upgrade() {
                pane.clear();
            }
        });
        pane
    }

    pub(super) fn widget(&self) -> &gtk::Box {
        &self.page
    }

    pub(super) fn open(
        self: &Rc<Self>,
        space: jwm_knowledge::store::SpaceId,
        root: RemoteLocation,
        target: RemoteLocation,
        video: bool,
    ) {
        self.clear();
        if !super::within(&root, &target) {
            self.status.set_text("媒体不在当前远程来源中。");
            return;
        }
        self.source.replace(Some(Selection {
            space,
            root: root.clone(),
            target: target.clone(),
            video,
        }));
        self.fallback.set_sensitive(true);
        self.video.set_visible(video);
        self.icon.set_visible(!video);
        self.status.set_text("正在连接远程媒体…");
        let cancel = gio::Cancellable::new();
        self.cancel.replace(Some(cancel.clone()));
        let epoch = self.epoch.get();
        let weak = Rc::downgrade(self);
        glib::spawn_future_local(async move {
            let result = async {
                super::verify_saved_root(space, &root).await?;
                let result = start(&target, &cancel).await?;
                super::verify_saved_root(space, &root).await?;
                Ok::<_, String>(result)
            }
            .await;
            let Some(pane) = weak.upgrade().filter(|pane| pane.epoch.get() == epoch) else {
                return;
            };
            match result {
                Ok((bridge, url, _)) => {
                    pane.bridge.replace(Some(bridge));
                    let stream = match Stream::for_uri(&url) {
                        Ok(stream) => stream,
                        Err(error) => {
                            pane.status.set_text(&error);
                            pane.clear_transport();
                            pane.start_compatibility();
                            return;
                        }
                    };
                    pane.attach_stream(stream);
                }
                Err(error) => {
                    pane.status.set_text(&format!("无法预览远程媒体。{error}"));
                    pane.clear_transport();
                }
            }
        });
    }

    fn attach_stream(self: &Rc<Self>, stream: Stream) {
        let pane = self;
        let _ = stream.set_rate(
            pane.rate
                .active_id()
                .and_then(|rate| rate.parse().ok())
                .unwrap_or(1.0),
        );
        let weak = Rc::downgrade(pane);
        stream.connect_notify_local(None, move |stream, property| {
            if property.name() == "playback-rate" {
                if let Some(pane) = weak.upgrade() {
                    pane.rate.set_active_id(Some(&stream.rate().to_string()));
                }
                return;
            }
            if matches!(
                property.name(),
                "prepared" | "playing" | "error" | "ended" | "duration"
            ) && let Some(pane) = weak.upgrade()
            {
                let current = pane.stream.borrow().as_ref() == Some(stream);
                if current {
                    pane.sync();
                }
            }
        });
        pane.stream.replace(Some(stream.clone()));
        pane.video.set_media_stream(Some(&stream));
        pane.controls.set_media_stream(Some(&stream));
        if pane.compatibility.borrow().is_some() {
            pane.review.replace_stream(&stream);
        } else {
            pane.review.set_stream(Some(&stream));
        }
        pane.sync();
    }

    fn start_compatibility(self: &Rc<Self>) {
        let Some(source) = self.source.borrow().clone() else {
            return;
        };
        if self.compatibility_cancel.borrow().is_some() {
            return;
        }
        self.compatibility_attempted.set(true);
        self.epoch.set(self.epoch.get().wrapping_add(1));
        let epoch = self.epoch.get();
        self.review.suspend();
        self.clear_decoder();
        self.clear_transport();
        self.compatibility.take();
        let cancel = gio::Cancellable::new();
        self.compatibility_cancel.replace(Some(cancel.clone()));
        self.fallback.set_sensitive(false);
        self.fallback_cancel.set_visible(true);
        self.fallback_status
            .set_text("正在校验远程文件并生成兼容格式，请稍候…");
        let weak = Rc::downgrade(self);
        glib::spawn_future_local(async move {
            let result = async {
                super::verify_saved_root(source.space, &source.root).await?;
                if !super::within(&source.root, &source.target) {
                    return Err("媒体不在当前已保存来源中。".to_owned());
                }
                let parent = source.target.parent().ok_or("远程媒体路径无效。")?;
                super::verify_route(&parent, &cancel).await?;
                let name = match &source.target {
                    RemoteLocation::Sftp { path, .. } => path.clone(),
                    RemoteLocation::Docker(location) => location.path.clone(),
                };
                let kind = if source.video {
                    crate::knowledge_ui::media_compat::OutputKind::Video
                } else {
                    crate::knowledge_ui::media_compat::OutputKind::Audio
                };
                let prepared = crate::knowledge_ui::media_compat::prepare(
                    crate::knowledge_ui::media_compat::Input::Remote {
                        uri: source.target.uri(),
                        name,
                    },
                    kind,
                    &cancel,
                )
                .await?;
                if cancel.is_cancelled() {
                    return Err("兼容转换已取消。".to_owned());
                }
                super::verify_saved_root(source.space, &source.root).await?;
                super::verify_route(&parent, &cancel).await?;
                if remote_ssh::nofollow_kind(&source.target.uri(), &cancel).await?
                    != Some(crate::remote_location::RemoteEntryKind::File)
                {
                    return Err("远程媒体已移除或不再是普通文件。".to_owned());
                }
                Ok::<_, String>(prepared)
            }
            .await;
            let Some(pane) = weak.upgrade().filter(|pane| pane.epoch.get() == epoch) else {
                return;
            };
            pane.compatibility_cancel.take();
            pane.fallback.set_sensitive(true);
            pane.fallback_cancel.set_visible(false);
            match result {
                Ok(prepared) => match Stream::for_uri(&prepared.uri()) {
                    Ok(stream) => {
                        pane.compatibility.replace(Some(prepared));
                        pane.fallback_status
                            .set_text("兼容格式已就绪；播放速率、循环和帧工具可继续使用。");
                        pane.attach_stream(stream.clone());
                        stream.play();
                    }
                    Err(error) => pane
                        .fallback_status
                        .set_text(&format!("兼容格式仍无法播放：{error}")),
                },
                Err(error) => pane
                    .fallback_status
                    .set_text(&format!("兼容转换失败：{error}")),
            }
        });
    }

    fn sync(self: &Rc<Self>) {
        let error = self
            .stream
            .borrow()
            .as_ref()
            .and_then(|stream| stream.error());
        if let Some(error) = error {
            self.play.set_sensitive(false);
            self.status.set_text(&format!("无法播放远程媒体。{error}"));
            if !self.compatibility_attempted.get() {
                self.start_compatibility();
            } else {
                self.fallback_status
                    .set_text("兼容格式仍无法解码，可重试转换或使用系统播放器。");
            }
            return;
        }

        let active = self.stream.borrow();
        let Some(stream) = active.as_ref() else {
            return;
        };
        self.play.set_sensitive(true);
        self.play.set_label(if stream.is_playing() {
            "暂停"
        } else {
            "播放"
        });
        self.controls.set_sensitive(stream.is_prepared());
        self.status.set_text(if stream.is_ended() {
            "播放结束"
        } else if stream.is_playing() {
            "正在播放远程媒体"
        } else if stream.is_prepared() {
            "已暂停"
        } else {
            "远程媒体已连接，点击播放"
        });
    }

    fn clear_transport(&self) {
        if let Some(cancel) = self.cancel.take() {
            cancel.cancel();
        }
        self.bridge.take();
    }

    fn clear_decoder(&self) {
        if let Some(stream) = self.stream.take() {
            stream.pause();
            self.controls.set_media_stream(None::<&gtk::MediaStream>);
            self.video.set_media_stream(None::<&gtk::MediaStream>);
            stream.clear();
        }
        self.play.set_sensitive(false);
        self.controls.set_sensitive(false);
    }
    fn clear_stream(&self) {
        self.review.clear();
        self.clear_decoder();
    }

    pub(super) fn clear(&self) {
        self.epoch.set(self.epoch.get().wrapping_add(1));
        if let Some(cancel) = self.compatibility_cancel.take() {
            cancel.cancel();
        }
        self.clear_stream();
        self.compatibility.take();
        self.source.take();
        self.compatibility_attempted.set(false);
        self.fallback.set_sensitive(false);
        self.fallback_cancel.set_visible(false);
        self.fallback_status.set_text("");
        self.clear_transport();
        self.play.set_sensitive(false);
        self.controls.set_sensitive(false);
        self.status.set_text("");
    }
}

impl Drop for Pane {
    fn drop(&mut self) {
        self.clear();
    }
}
fn message(error: impl std::fmt::Display) -> String {
    error.to_string()
}

// Read-only access to the exact authenticated preview already mounted in a comparison.
impl super::Embedded {
    pub(in crate::knowledge_ui) fn comparison_media(&self) -> Option<gtk::MediaStream> {
        self.session
            .borrow()
            .as_ref()?
            .media
            .stream
            .borrow()
            .as_ref()
            .map(|stream| stream.clone().upcast())
    }
    pub(in crate::knowledge_ui) fn comparison_text(&self) -> Option<String> {
        let session = self.session.borrow();
        let session = session.as_ref()?;
        if session.pending.borrow().is_some()
            || session.preview.visible_child_name().as_deref() != Some("text")
        {
            return None;
        }
        session.document.comparison_text()
    }
    pub(in crate::knowledge_ui) fn comparison_scroll(&self) -> Option<gtk::Adjustment> {
        self.session.borrow().as_ref()?.document.comparison_scroll()
    }
    pub(in crate::knowledge_ui) fn comparison_web(
        &self,
    ) -> Option<Rc<crate::knowledge_ui::source_browser::preview::web::Pane>> {
        Some(self.session.borrow().as_ref()?.web.clone())
    }
    pub(in crate::knowledge_ui) fn comparison_texture(&self) -> Option<gtk::gdk::Texture> {
        let session = self.session.borrow();
        let session = session.as_ref()?;
        if session.pending.borrow().is_some()
            || session.preview.visible_child_name().as_deref() != Some("image")
        {
            return None;
        }
        session.image.comparison_texture()
    }
}

/// Owns one verified seekable relay; dropping it cancels sockets and remote reads.
pub(in crate::knowledge_ui) struct GalleryRelay {
    _bridge: Bridge,
}

pub(in crate::knowledge_ui) async fn gallery_relay(
    space: jwm_knowledge::store::SpaceId,
    root: &RemoteLocation,
    target: &RemoteLocation,
    cancel: &gio::Cancellable,
) -> Result<(GalleryRelay, String), String> {
    if !super::within(root, target) {
        return Err("视频不在已授权的远程来源中。".into());
    }
    let witness = super::marks::Target {
        root: root.clone(),
        location: target.clone(),
        kind: crate::remote_location::RemoteEntryKind::File,
    };
    super::verify_saved_root(space, root).await?;
    super::marks::verify(&witness, cancel).await?;
    let (bridge, url, _) = start(target, cancel).await?;
    super::marks::verify(&witness, cancel).await?;
    super::verify_saved_root(space, root).await?;
    if cancel.is_cancelled() {
        return Err("视频预览已取消。".into());
    }
    Ok((GalleryRelay { _bridge: bridge }, url))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn request_bounds_and_single_range_semantics() {
        assert_eq!(
            parse_request(
                "HEAD /token HTTP/1.1\r\nHost: 127.0.0.1:7\r\n\r\n",
                "/token",
                "127.0.0.1:7",
                100
            ),
            Ok(Request {
                head: true,
                range: None
            })
        );
        assert_eq!(parse_range("bytes=20-39", 100), Ok((20, 39)));
        assert_eq!(parse_range("bytes=-10", 100), Ok((90, 99)));
        assert_eq!(parse_range("bytes=90-", 100), Ok((90, 99)));
        for range in [
            "bytes=100-",
            "bytes=0-1,2-3",
            "bytes=-0",
            "bytes=7-2",
            "bits=0-2",
            "bytes=+1-2",
            "bytes=0-+2",
        ] {
            assert!(parse_range(range, 100).is_err());
        }
        assert_eq!(
            parse_request(
                "GET /wrong HTTP/1.1\r\nHost: 127.0.0.1:7\r\n\r\n",
                "/token",
                "127.0.0.1:7",
                100
            ),
            Err(404)
        );
        assert_eq!(
            parse_request(
                "GET /token HTTP/1.1\r\nHost: 127.0.0.1:7\r\nOrigin: http://evil\r\n\r\n",
                "/token",
                "127.0.0.1:7",
                100
            ),
            Err(403)
        );
    }

    fn response(url: &str, method: &str, range: Option<&str>) -> Vec<u8> {
        let address = url.strip_prefix("http://").unwrap();
        let (host, suffix) = address.split_once('/').unwrap();
        let mut socket = TcpStream::connect(host).unwrap();
        socket
            .set_read_timeout(Some(Duration::from_secs(8)))
            .unwrap();
        write!(socket, "{method} /{suffix} HTTP/1.1\r\nHost: {host}\r\n").unwrap();
        if let Some(range) = range {
            write!(socket, "Range: {range}\r\n").unwrap();
        }
        socket.write_all(b"\r\n").unwrap();
        let mut response = Vec::new();
        socket.read_to_end(&mut response).unwrap();
        response
    }

    #[test]
    #[ignore = "requires private loopback SFTP, native GTK and FFmpeg"]
    fn native_remote_compat_automatic_once_retry_cancel_and_revoke() {
        gtk::init().unwrap();
        let root = super::super::parse_root(&std::env::var("JWM_KNOWLEDGE_SFTP_FIXTURE").unwrap())
            .unwrap();
        let mut store = jwm_knowledge::store::Store::from_environment().unwrap();
        let space = store
            .create_space("Remote compatibility acceptance")
            .unwrap();
        store.add_remote_source(space, &root.uri()).unwrap();
        let app = gtk::Application::builder()
            .application_id("org.jwm.Files.RemoteCompatAcceptance")
            .flags(gio::ApplicationFlags::NON_UNIQUE)
            .build();
        app.register(gio::Cancellable::NONE).unwrap();
        let pane = Pane::new();
        let window = gtk::ApplicationWindow::builder()
            .application(&app)
            .child(pane.widget())
            .default_width(760)
            .default_height(640)
            .build();
        window.present();
        glib::MainContext::default()
            .block_on(remote_ssh::ensure_history_mount(
                &root.uri(),
                &window,
                &gio::Cancellable::new(),
            ))
            .unwrap();
        fn until(check: impl Fn() -> bool) {
            let deadline = Instant::now() + Duration::from_secs(30);
            loop {
                while glib::MainContext::default().pending() {
                    glib::MainContext::default().iteration(false);
                }
                if check() {
                    return;
                }
                assert!(
                    Instant::now() < deadline,
                    "remotecompatibilitystate didnotsettle"
                );
                thread::sleep(Duration::from_millis(10));
            }
        }
        let target = root.child(std::ffi::OsStr::new("sample.mp4")).unwrap();
        pane.open(space, root.clone(), target.clone(), true);
        until(|| {
            pane.stream
                .borrow()
                .as_ref()
                .is_some_and(|stream| stream.is_prepared())
        });
        pane.rate.set_active_id(Some("1.5"));
        let mut widgets = vec![pane.review.widget().clone().upcast::<gtk::Widget>()];
        let mut loop_button = None;
        while let Some(widget) = widgets.pop() {
            if widget.widget_name() == "jwm-media-review-loop" {
                loop_button = widget.clone().downcast::<gtk::ToggleButton>().ok();
            }
            let mut child = widget.first_child();
            while let Some(widget) = child {
                child = widget.next_sibling();
                widgets.push(widget);
            }
        }
        loop_button.unwrap().set_active(true);
        let original = pane.stream.borrow().clone().unwrap();
        original.set_error(glib::Error::new(
            gio::IOErrorEnum::NotSupported,
            "fixture decoder error",
        ));
        until(|| {
            pane.compatibility.borrow().is_some()
                && pane
                    .stream
                    .borrow()
                    .as_ref()
                    .is_some_and(|stream| stream.is_prepared())
        });
        assert!(pane.compatibility_attempted.get());
        assert!(pane.compatibility_cancel.borrow().is_none());
        assert!(!pane.fallback_cancel.is_visible());
        let path = pane
            .compatibility
            .borrow()
            .as_ref()
            .unwrap()
            .path()
            .to_path_buf();
        assert!(path.exists());
        assert!(pane.fallback_status.text().contains("兼容格式已就绪"));
        let converted = pane.stream.borrow().clone().unwrap();
        assert_eq!(converted.rate(), 1.5);
        assert!(converted.has_video());
        assert!(
            converted.is_loop(),
            "decoder swap must preserve whole-loop setting"
        );
        converted.set_error(glib::Error::new(
            gio::IOErrorEnum::NotSupported,
            "fixture repeated decoder error",
        ));
        assert!(pane.compatibility_cancel.borrow().is_none());
        assert_eq!(pane.compatibility.borrow().as_ref().unwrap().path(), path);
        assert!(pane.fallback_status.text().contains("仍无法解码"));
        pane.fallback.emit_clicked();
        assert!(pane.compatibility_cancel.borrow().is_some());
        pane.fallback_cancel.emit_clicked();
        assert!(pane.compatibility_cancel.borrow().is_none());
        assert!(pane.fallback_status.text().contains("已取消"));
        pane.clear();
        assert!(!path.exists());
        assert!(pane.source.borrow().is_none());
        assert!(pane.stream.borrow().is_none());
        assert!(!pane.fallback.is_sensitive());
        store.remove_remote_source(space, &root.uri()).unwrap();
        pane.open(space, root, target, true);
        pane.fallback.emit_clicked();
        until(|| pane.compatibility_cancel.borrow().is_none());
        assert!(pane.compatibility.borrow().is_none());
        assert!(pane.fallback_status.text().contains("移除"));
        pane.clear();
        window.close();
    }

    #[test]
    #[ignore = "requires a private loopback SFTP fixture, media backend, and native display"]
    fn native_sftp_media_ranges_play_and_seek_before_full_download() {
        let root = super::super::parse_root(&std::env::var("JWM_KNOWLEDGE_SFTP_FIXTURE").unwrap())
            .unwrap();
        assert!(
            matches!(&root, RemoteLocation::Sftp {server,path} if server.contains("@127.0.0.1:") && path.starts_with("/tmp"))
        );
        gtk::init().unwrap();
        let app = gtk::Application::builder()
            .application_id("org.jwm.Files.RemoteMediaAcceptance")
            .flags(gio::ApplicationFlags::NON_UNIQUE)
            .build();
        app.register(gio::Cancellable::NONE).unwrap();
        let video = gtk::Video::builder().autoplay(false).build();
        let window = gtk::ApplicationWindow::builder()
            .application(&app)
            .child(&video)
            .default_width(600)
            .default_height(400)
            .build();
        window.present();
        let cancel = gio::Cancellable::new();
        let target = root.child(std::ffi::OsStr::new("large.wav")).unwrap();
        let (bridge, url, size) = glib::MainContext::default().block_on(async {
            remote_ssh::list(&root.uri(), &window, &cancel)
                .await
                .unwrap();
            start(&target, &cancel).await.unwrap()
        });
        assert!(size >= 32 * 1024 * 1024);
        let head = response(&url, "HEAD", None);
        assert!(head.starts_with(b"HTTP/1.1 200 OK\r\n"));
        assert!(head.ends_with(b"\r\n\r\n"));
        assert_eq!(bridge.served.load(Ordering::Relaxed), 0);
        let tail = response(&url, "GET", Some("bytes=-1024"));
        assert!(tail.starts_with(b"HTTP/1.1 206 Partial Content\r\n"));
        assert!(tail.ends_with(&[0; 1024]));
        assert_eq!(bridge.served.load(Ordering::Relaxed), 1024);
        let invalid = response(&url, "GET", Some("bytes=999999999999-"));
        assert!(invalid.starts_with(b"HTTP/1.1 416 Error\r\n"));
        let media = Stream::for_uri(&url).unwrap();
        media.set_muted(true);
        video.set_media_stream(Some(&media));
        media.play();
        let context = glib::MainContext::default();
        let until = |check: &dyn Fn() -> bool| {
            let deadline = Instant::now() + Duration::from_secs(15);
            while Instant::now() < deadline {
                while context.pending() {
                    context.iteration(false);
                }
                assert!(media.error().is_none(), "{:?}", media.error());
                if check() {
                    return;
                }
                thread::sleep(Duration::from_millis(10));
            }
            panic!("remote media state did not advance");
        };
        until(&|| media.is_prepared() && media.timestamp() > 100_000);
        for rate in [0.5, 2.0] {
            media.set_rate(rate).unwrap();
            let settle = Instant::now() + Duration::from_millis(200);
            until(&|| Instant::now() > settle);
            let started = Instant::now();
            let before = media.timestamp();
            until(&|| started.elapsed() > Duration::from_millis(600));
            let actual =
                (media.timestamp() - before) as f64 / 1_000_000.0 / started.elapsed().as_secs_f64();
            assert!(
                (actual - rate).abs() < 0.25,
                "remote rate {rate} measured {actual}"
            );
        }
        media.set_rate(1.0).unwrap();
        assert!(
            bridge.served.load(Ordering::Relaxed) < size / 2,
            "playback downloaded entire media"
        );
        media.pause();
        let paused_at = media.timestamp();
        let pause_deadline = Instant::now() + SOCKET_TIMEOUT + Duration::from_millis(200);
        while Instant::now() < pause_deadline {
            while context.pending() {
                context.iteration(false);
            }
            assert!(media.error().is_none(), "{:?}", media.error());
            thread::sleep(Duration::from_millis(20));
        }
        media.play();
        until(&|| media.timestamp() > paused_at + 100_000);
        let near_end = media.duration() - 10_000_000;
        assert!(near_end > 30_000_000);
        media.seek(near_end);
        until(&|| !media.is_seeking() && media.timestamp() > near_end - 1_000_000);
        assert!(
            bridge.served.load(Ordering::Relaxed) < size / 2,
            "seek downloaded entire media"
        );
        media.pause();
        video.set_media_stream(None::<&gtk::MediaStream>);
        media.clear();
        let port = url
            .strip_prefix("http://")
            .unwrap()
            .split('/')
            .next()
            .unwrap()
            .to_owned();
        drop(bridge);
        let deadline = Instant::now() + Duration::from_secs(4);
        while TcpStream::connect(&port).is_ok() && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(20));
        }
        assert!(
            TcpStream::connect(&port).is_err(),
            "cancelled media listener remained open"
        );
        let pane = Pane::new();
        window.set_child(Some(pane.widget()));
        let video_target = root.child(std::ffi::OsStr::new("sample.mp4")).unwrap();
        let mut store = jwm_knowledge::store::Store::from_environment().unwrap();
        let space = store.create_space("Remote playback grant").unwrap();
        store.add_remote_source(space, &root.uri()).unwrap();
        pane.open(space, root.clone(), video_target, true);
        let deadline = Instant::now() + Duration::from_secs(15);
        while !pane.play.is_sensitive() && Instant::now() < deadline {
            while context.pending() {
                context.iteration(false);
            }
            thread::sleep(Duration::from_millis(10));
        }
        assert!(pane.play.is_sensitive(), "{}", pane.status.text());
        let remote_video = pane.stream.borrow().clone().unwrap();
        assert!(!remote_video.is_playing());
        remote_video.set_muted(true);
        pane.play.emit_clicked();
        let deadline = Instant::now() + Duration::from_secs(15);
        while Instant::now() < deadline {
            while context.pending() {
                context.iteration(false);
            }
            assert!(remote_video.error().is_none(), "{:?}", remote_video.error());
            if remote_video.is_prepared()
                && remote_video.has_video()
                && remote_video.timestamp() > 100_000
            {
                break;
            }
            thread::sleep(Duration::from_millis(10));
        }
        assert!(remote_video.is_prepared() && remote_video.has_video());
        assert_eq!(
            (
                remote_video.intrinsic_width(),
                remote_video.intrinsic_height()
            ),
            (96, 64)
        );
        pane.clear();
        assert!(!remote_video.is_playing());
        assert!(pane.stream.borrow().is_none());
        assert!(pane.bridge.borrow().is_none());
        window.close();
    }
}

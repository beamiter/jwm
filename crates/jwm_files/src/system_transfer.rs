//! File transfer formats shared with other Linux desktop applications.
use crate::remote_upload::SelectedSource;
use gtk::{gdk, gio, glib, prelude::*};
use gtk4 as gtk;
use std::{cell::RefCell, collections::HashSet, path::PathBuf, rc::Rc, time::Duration};

const GNOME_FILES: &str = "x-special/gnome-copied-files";
const URI_LIST: &str = "text/uri-list";
const KDE_CUT: &str = "application/x-kde-cutselection";
const MIME_TYPES: [&str; 2] = [GNOME_FILES, URI_LIST];
const TRANSFER_LIMIT: usize = 1024 * 1024;
const ITEM_LIMIT: usize = 128;

thread_local! {
    static PUBLISHED: RefCell<Option<Published>> = const { RefCell::new(None) };
}

struct Published {
    content: gdk::ContentProvider,
    cut: bool,
}

pub(super) struct Transfer {
    pub(super) paths: Vec<PathBuf>,
    pub(super) cut: bool,
}

pub(super) fn provider(paths: &[PathBuf], cut: bool) -> Result<gdk::ContentProvider, &'static str> {
    let (gnome, uris) = encode(paths, cut)?;
    Ok(gdk::ContentProvider::new_union(&[
        gdk::ContentProvider::for_bytes(GNOME_FILES, &glib::Bytes::from_owned(gnome)),
        gdk::ContentProvider::for_bytes(URI_LIST, &glib::Bytes::from_owned(uris)),
        gdk::ContentProvider::for_bytes(
            KDE_CUT,
            &glib::Bytes::from_static(if cut { b"1" } else { b"0" }),
        ),
    ]))
}

pub(super) fn publish(
    clipboard: &gdk::Clipboard,
    paths: &[PathBuf],
    cut: bool,
) -> Result<(), &'static str> {
    let content = provider(paths, cut)?;
    clipboard
        .set_content(Some(&content))
        .map_err(|_| "无法设置系统文件剪贴板。")?;
    PUBLISHED.with_borrow_mut(|published| *published = Some(Published { content, cut }));
    Ok(())
}

pub(super) fn owns(clipboard: &gdk::Clipboard) -> bool {
    owned_cut(clipboard).is_some()
}

pub(super) fn owned_cut(clipboard: &gdk::Clipboard) -> Option<bool> {
    PUBLISHED.with_borrow(|published| {
        let published = published.as_ref()?;
        (clipboard.is_local() && clipboard.content().as_ref() == Some(&published.content))
            .then_some(published.cut)
    })
}

pub(super) fn clear_owned(clipboard: &gdk::Clipboard) {
    if owns(clipboard) {
        let _ = clipboard.set_content(None::<&gdk::ContentProvider>);
        PUBLISHED.with_borrow_mut(|published| *published = None);
    }
}

pub(super) fn has_files(clipboard: &gdk::Clipboard) -> bool {
    MIME_TYPES
        .iter()
        .any(|mime| clipboard.formats().contain_mime_type(mime))
}

struct ClipboardObservation {
    clipboard: gdk::Clipboard,
    handler: Option<glib::SignalHandlerId>,
}

impl Drop for ClipboardObservation {
    fn drop(&mut self) {
        if let Some(handler) = self.handler.take() {
            self.clipboard.disconnect(handler);
        }
    }
}

pub(super) fn read(
    clipboard: &gdk::Clipboard,
) -> impl std::future::Future<Output = Result<Transfer, String>> + use<> {
    const CHANGED: &str = "文件剪贴板已变化，请重新粘贴。";
    let changed = std::rc::Rc::new(std::cell::Cell::new(false));
    let handler = clipboard.connect_changed({
        let changed = changed.clone();
        move |_| changed.set(true)
    });
    let observation = ClipboardObservation {
        clipboard: clipboard.clone(),
        handler: Some(handler),
    };
    async move {
        let observation = observation;
        if changed.get() {
            return Err(CHANGED.into());
        }
        let clipboard = &observation.clipboard;
        let formats = clipboard.formats();
        let offered: Vec<_> = MIME_TYPES
            .into_iter()
            .filter(|mime| formats.contain_mime_type(mime))
            .collect();
        if offered.is_empty() {
            return Err("请先复制或剪切要粘贴的项目。".into());
        }
        let result = glib::future_with_timeout(Duration::from_secs(5), async {
            let (stream, mime) = clipboard
                .read_future(&offered, glib::Priority::DEFAULT)
                .await
                .map_err(|error| format!("无法读取文件剪贴板：{error}"))?;
            let mut transfer = read_stream(&stream, &mime).await?;
            if mime == URI_LIST && formats.contain_mime_type(KDE_CUT) {
                let (stream, _) = clipboard
                    .read_future(&[KDE_CUT], glib::Priority::DEFAULT)
                    .await
                    .map_err(|error| format!("无法读取剪切标记：{error}"))?;
                let mut flag = Vec::new();
                loop {
                    let chunk = stream
                        .read_bytes_future(2, glib::Priority::DEFAULT)
                        .await
                        .map_err(|error| format!("无法读取剪切标记：{error}"))?;
                    if chunk.is_empty() {
                        break;
                    }
                    flag.extend_from_slice(&chunk);
                    if flag.len() > 1 {
                        return Err("文件剪切标记无效，请重新复制项目。".into());
                    }
                }
                transfer.cut = match flag.as_slice() {
                    b"1" => true,
                    b"0" => false,
                    _ => return Err("文件剪切标记无效，请重新复制项目。".into()),
                };
            }
            Ok(transfer)
        })
        .await
        .map_err(|_| "读取文件剪贴板超时，请重新复制项目。".to_owned());
        if changed.get() {
            return Err(CHANGED.into());
        }
        result?
    }
}

async fn read_stream(stream: &gio::InputStream, mime: &str) -> Result<Transfer, String> {
    let mut bytes = Vec::new();
    loop {
        let chunk = stream
            .read_bytes_future(16 * 1024, glib::Priority::DEFAULT)
            .await
            .map_err(|error| format!("无法读取文件列表：{error}"))?;
        if chunk.is_empty() {
            break;
        }
        if bytes.len() + chunk.len() > TRANSFER_LIMIT {
            return Err("文件列表过大，请减少所选项目。".into());
        }
        bytes.extend_from_slice(&chunk);
    }
    decode(mime, &bytes).map_err(str::to_owned)
}

fn encode(paths: &[PathBuf], cut: bool) -> Result<(Vec<u8>, Vec<u8>), &'static str> {
    if paths.is_empty() || paths.len() > ITEM_LIMIT || paths.iter().any(|path| !path.is_absolute())
    {
        return Err("请选择最多 128 个本地项目。发送的路径必须是绝对路径。");
    }
    let uris: Vec<_> = paths
        .iter()
        .map(|path| gio::File::for_path(path).uri())
        .collect();
    let gnome = format!("{}\n{}", if cut { "cut" } else { "copy" }, uris.join("\n")).into_bytes();
    let list = format!("{}\r\n", uris.join("\r\n")).into_bytes();
    if gnome.len() > TRANSFER_LIMIT || list.len() > TRANSFER_LIMIT {
        return Err("文件列表过大，请减少所选项目。");
    }
    Ok((gnome, list))
}

fn decode(mime: &str, bytes: &[u8]) -> Result<Transfer, &'static str> {
    if bytes.len() > TRANSFER_LIMIT {
        return Err("文件列表过大，请减少所选项目。");
    }
    let text = std::str::from_utf8(bytes).map_err(|_| "文件 URI 列表编码无效。")?;
    let mut lines = text.lines();
    let cut = if mime == GNOME_FILES {
        match lines.next() {
            Some("cut") => true,
            Some("copy") => false,
            _ => return Err("文件剪贴板操作无效，请重新复制项目。"),
        }
    } else if mime == URI_LIST {
        false
    } else {
        return Err("不支持的文件剪贴板格式。");
    };
    let mut paths = Vec::new();
    let mut seen = HashSet::new();
    for (index, line) in lines
        .filter(|line| !line.is_empty() && !line.starts_with('#'))
        .enumerate()
    {
        if index == ITEM_LIMIT {
            return Err("一次最多粘贴 128 个项目。");
        }
        let path = crate::native_path::local_file_uri(line, 16 * 1024)
            .map_err(|_| "仅支持本地文件 URI，请先挂载网络位置。")?;
        if path.file_name().is_none() {
            return Err("不能传输文件系统根目录。");
        }
        if seen.insert(path.clone()) {
            paths.push(path);
        }
    }
    if paths.is_empty() {
        return Err("文件剪贴板为空。");
    }
    Ok(Transfer { paths, cut })
}

fn accepts_uri_copy(drop: &gdk::Drop) -> bool {
    drop.actions().contains(gdk::DragAction::COPY) && drop.formats().contain_mime_type(URI_LIST)
}

async fn read_drop(drop: &gdk::Drop) -> Result<Transfer, String> {
    glib::future_with_timeout(Duration::from_secs(5), async {
        let (stream, mime) = drop
            .read_future(&[URI_LIST], glib::Priority::DEFAULT)
            .await
            .map_err(|error| format!("无法读取拖放项目：{error}"))?;
        read_stream(&stream, &mime).await
    })
    .await
    .map_err(|_| "读取拖放项目超时，请重试。".to_owned())?
}

pub(super) fn install_drop(
    destination: &impl IsA<gtk::Widget>,
    state: &crate::Shared,
    status: &gtk::Label,
) {
    let formats = gdk::ContentFormats::new(&[URI_LIST]);
    let target = gtk::DropTargetAsync::new(Some(formats), gdk::DragAction::COPY);
    target.connect_accept(|_, drop| {
        accepts_uri_copy(drop)
            && !drop
                .drag()
                .is_some_and(|drag| crate::drop_copy_ui::is_active_drag(&drag))
    });
    target.connect_drop({
        let (state, status) = (std::rc::Rc::downgrade(state), status.downgrade());
        move |_, drop, _, _| {
            let (Some(state), Some(status)) = (state.upgrade(), status.upgrade()) else {
                return false;
            };
            let destination = {
                let browser = state.borrow();
                if browser.pending.is_some() || browser.dialog_open {
                    return false;
                }
                browser
                    .parent
                    .clone()
                    .map(|parent| (parent, browser.path().clone()))
            };
            let Some((parent, path)) = destination else {
                return false;
            };
            let detail = format!("拖放 → {}", crate::trash_ui::display_path(path.as_os_str()));
            let Some(reserved) = crate::transfer_queue::reserve(&state, &status, detail) else {
                return false;
            };
            let operations = state.borrow().copy_operations.clone();
            let drop = drop.clone();
            glib::MainContext::default().spawn_local(async move {
                let accepted = match read_drop(&drop).await {
                    Ok(transfer) => crate::copy_ui::prepare_external(
                        reserved,
                        parent,
                        path,
                        transfer.paths,
                        false,
                        operations,
                    ),
                    Err(error) => {
                        reserved.0.complete(Err(error));
                        false
                    }
                };
                drop.finish(if accepted {
                    gdk::DragAction::COPY
                } else {
                    gdk::DragAction::empty()
                });
            });
            true
        }
    });
    destination.add_controller(target);
}

struct DropReceipt {
    drop: gdk::Drop,
    action: gdk::DragAction,
}

impl DropReceipt {
    fn accept(&mut self) {
        self.action = gdk::DragAction::COPY;
    }
}

impl Drop for DropReceipt {
    fn drop(&mut self) {
        self.drop.finish(self.action);
    }
}

/// Upload retains the source witness for an authenticated JWM drag and reads
/// the standard URI offer from other apps. The destination rechecks the release key.
pub(super) fn install_upload_drop<K: 'static>(
    widget: &impl IsA<gtk::Widget>,
    capture: impl Fn() -> Option<K> + 'static,
    receive: impl Fn(K, Vec<SelectedSource>) -> bool + 'static,
    failed: impl Fn(K, &str) + 'static,
) {
    let formats = gdk::ContentFormats::new(&[URI_LIST]);
    let target = gtk::DropTargetAsync::new(Some(formats), gdk::DragAction::COPY);
    let capture = Rc::new(capture);
    target.connect_accept({
        let capture = capture.clone();
        move |_, drop| accepts_uri_copy(drop) && capture().is_some()
    });
    let (receive, failed) = (Rc::new(receive), Rc::new(failed));
    target.connect_drop(move |_, drop, _, _| {
        if !accepts_uri_copy(drop) {
            return false;
        }
        let Some(key) = capture() else {
            return false;
        };
        let mut receipt = DropReceipt {
            drop: drop.clone(),
            action: gdk::DragAction::empty(),
        };
        if let Some(source) = drop
            .drag()
            .as_ref()
            .and_then(crate::drop_copy_ui::upload_source)
        {
            match source {
                Ok(source) => {
                    if receive(key, vec![source]) {
                        receipt.accept();
                    }
                }
                Err(error) => failed(key, error),
            }
            return true;
        }
        let (receive, failed) = (receive.clone(), failed.clone());
        glib::MainContext::default().spawn_local(async move {
            match read_drop(&receipt.drop).await {
                Ok(transfer) => {
                    let sources = transfer
                        .paths
                        .into_iter()
                        .map(SelectedSource::new)
                        .collect();
                    if receive(key, sources) {
                        receipt.accept();
                    }
                }
                Err(error) => failed(key, &error),
            }
        });
        true
    });
    widget.add_controller(target);
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{ffi::OsStr, os::unix::ffi::OsStrExt, path::Path};

    #[test]
    fn file_transfer_round_trips_native_names_and_action() {
        let paths = vec![
            PathBuf::from("/tmp/a space%中文"),
            Path::new(OsStr::from_bytes(b"/tmp/raw\x80\nname")).into(),
        ];
        for cut in [false, true] {
            let (gnome, uris) = encode(&paths, cut).unwrap();
            let actual = decode(GNOME_FILES, &gnome).unwrap();
            assert_eq!(actual.paths, paths);
            assert_eq!(actual.cut, cut);
            assert_eq!(decode(URI_LIST, &uris).unwrap().paths, paths);
            assert!(!decode(URI_LIST, &uris).unwrap().cut);
        }
    }

    #[test]
    fn file_transfer_rejects_partial_remote_and_oversized_requests() {
        for value in [
            "file:///tmp/a\r\nsmb://remote/a\r\n",
            "file:///\r\n",
            "file:///a/../b\r\n",
            "file:///a%00\r\n",
        ] {
            assert!(decode(URI_LIST, value.as_bytes()).is_err());
        }
        assert!(decode(GNOME_FILES, b"move\nfile:///tmp/a").is_err());
        let too_many: Vec<_> = (0..=ITEM_LIMIT)
            .map(|i| PathBuf::from(format!("/tmp/{i}")))
            .collect();
        assert!(encode(&too_many, false).is_err());
        assert!(decode(URI_LIST, vec![b'a'; TRANSFER_LIMIT + 1].as_slice()).is_err());
        assert_eq!(
            decode(URI_LIST, b"# ignored\r\nfile:///tmp/a\r\nfile:///tmp/a\r\n")
                .unwrap()
                .paths,
            vec![PathBuf::from("/tmp/a")]
        );
    }

    #[test]
    #[ignore = "requires a private X11 or Wayland display"]
    fn clipboard_external_source() {
        let Some(ready) = std::env::var_os("JWM_FILE_CLIPBOARD_READY") else {
            return;
        };
        gtk::init().unwrap();
        let clipboard = gdk::Display::default().unwrap().clipboard();
        let paths = vec![
            PathBuf::from("/tmp/space%中文"),
            Path::new(OsStr::from_bytes(b"/tmp/raw\x80\nname")).into(),
        ];
        publish(&clipboard, &paths, true).unwrap();
        std::fs::write(ready, b"ready").unwrap();
        let loop_ = glib::MainLoop::new(None, false);
        glib::timeout_add_seconds_local_once(15, {
            let loop_ = loop_.clone();
            move || loop_.quit()
        });
        loop_.run();
    }

    #[test]
    #[ignore = "requires a private X11 or Wayland display"]
    fn clipboard_reads_other_process_and_tracks_ownership() {
        gtk::init().unwrap();
        let ready =
            std::env::temp_dir().join(format!("jwm-files-clipboard-{}", std::process::id()));
        let mut child = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "system_transfer::tests::clipboard_external_source",
                "--exact",
                "--ignored",
                "--nocapture",
            ])
            .env("JWM_FILE_CLIPBOARD_READY", &ready)
            .stdout(std::process::Stdio::null())
            .spawn()
            .unwrap();
        let result = glib::MainContext::default().block_on(async {
            for _ in 0..100 {
                if ready.exists() {
                    break;
                }
                glib::timeout_future(Duration::from_millis(25)).await;
            }
            assert!(ready.exists(), "external clipboard source became ready");
            let clipboard = gdk::Display::default().unwrap().clipboard();
            for _ in 0..40 {
                if has_files(&clipboard) {
                    break;
                }
                glib::timeout_future(Duration::from_millis(25)).await;
            }
            assert!(has_files(&clipboard));
            assert!(!owns(&clipboard));
            let transfer = read(&clipboard).await?;
            assert!(transfer.cut);
            assert_eq!(
                transfer.paths,
                vec![
                    PathBuf::from("/tmp/space%中文"),
                    Path::new(OsStr::from_bytes(b"/tmp/raw\x80\nname")).to_path_buf()
                ]
            );
            publish(&clipboard, &[PathBuf::from("/tmp/own")], false).unwrap();
            assert!(owns(&clipboard));
            let requested = read(&clipboard);
            publish(&clipboard, &[PathBuf::from("/tmp/replaced")], true).unwrap();
            assert!(matches!(requested.await, Err(message) if message.contains("剪贴板已变化")));
            let current = read(&clipboard).await?;
            assert!(current.cut);
            assert_eq!(current.paths, [PathBuf::from("/tmp/replaced")]);
            clear_owned(&clipboard);
            assert!(!owns(&clipboard));
            Ok::<_, String>(())
        });
        let _ = child.kill();
        let _ = child.wait();
        let _ = std::fs::remove_file(ready);
        result.unwrap();
    }

    #[test]
    #[ignore = "private X11 external URI drag fixture"]
    fn external_uri_drag_source() {
        let Some(source) = std::env::var_os("JWM_FILE_EXTERNAL_DRAG_SOURCE") else {
            return;
        };
        let ready = std::env::var_os("JWM_FILE_EXTERNAL_DRAG_READY").unwrap();
        let app = gtk::Application::builder()
            .application_id("org.jwm.Files.ExternalUriDragSource")
            .flags(gio::ApplicationFlags::NON_UNIQUE)
            .build();
        app.connect_activate(move |app| {
            let label = gtk::Label::new(Some("External URI file"));
            let drag = gtk::DragSource::new();
            drag.set_actions(gdk::DragAction::COPY);
            let source = PathBuf::from(&source);
            drag.connect_prepare(move |_, x, y| {
                let transfer = provider(std::slice::from_ref(&source), false);
                eprintln!(
                    "external URI source prepare at ({x:.1}, {y:.1}), provider={}",
                    transfer.is_ok()
                );
                transfer.ok()
            });
            drag.connect_drag_begin(|_, _| eprintln!("external URI source drag began"));
            drag.connect_drag_end(|_, _, delete| {
                eprintln!("external URI source drag ended, delete={delete}")
            });
            label.add_controller(drag);
            let window = gtk::ApplicationWindow::builder()
                .application(app)
                .title("JWM Files External URI Source")
                .default_width(350)
                .default_height(250)
                .child(&label)
                .build();
            let ready = ready.clone();
            window.connect_map(move |_| {
                std::fs::write(&ready, b"ready").unwrap();
            });
            window.present();
        });
        app.run_with_args(&["external-uri-source"]);
    }

    #[test]
    #[ignore = "requires a private 2400x1000 X11 display and xdotool"]
    fn external_uri_drag_copies_exact_file_between_processes() {
        use std::{process::Command, time::Instant};
        fn label_with_text(widget: &gtk::Widget, text: &str) -> Option<gtk::Label> {
            if let Some(label) = widget.downcast_ref::<gtk::Label>()
                && label.text() == text
            {
                return Some(label.clone());
            }
            let mut child = widget.first_child();
            while let Some(widget) = child {
                if let Some(found) = label_with_text(&widget, text) {
                    return Some(found);
                }
                child = widget.next_sibling();
            }
            None
        }
        fn named_widget(widget: &gtk::Widget, name: &str) -> Option<gtk::Widget> {
            if widget.widget_name() == name {
                return Some(widget.clone());
            }
            let mut child = widget.first_child();
            while let Some(widget) = child {
                if let Some(found) = named_widget(&widget, name) {
                    return Some(found);
                }
                child = widget.next_sibling();
            }
            None
        }
        fn primary_view(widget: &gtk::Widget) -> Option<gtk::Stack> {
            if let Some(stack) = widget.downcast_ref::<gtk::Stack>()
                && stack.child_by_name("list").is_some()
                && stack.child_by_name("grid").is_some()
            {
                return Some(stack.clone());
            }
            let mut child = widget.first_child();
            while let Some(widget) = child {
                if let Some(found) = primary_view(&widget) {
                    return Some(found);
                }
                child = widget.next_sibling();
            }
            None
        }
        fn xd(args: &[&str]) -> String {
            let result = Command::new("xdotool").args(args).output().unwrap();
            assert!(
                result.status.success(),
                "xdotool {args:?}: {}",
                String::from_utf8_lossy(&result.stderr)
            );
            String::from_utf8(result.stdout).unwrap().trim().into()
        }
        gtk::init().unwrap();
        assert_eq!(
            gdk::Display::default().unwrap().type_().name(),
            "GdkX11Display"
        );
        assert_eq!(xd(&["getdisplaygeometry"]), "2400 1000");
        let root = std::env::temp_dir().join(format!("jwm-external-drag-{}", std::process::id()));
        std::fs::create_dir(&root).unwrap();
        let source = root.join(OsStr::from_bytes(b"raw-%20-\x80.txt"));
        let target = root.join("destination");
        let ready = root.join("ready");
        std::fs::create_dir(&target).unwrap();
        std::fs::write(&source, b"external URI exact payload").unwrap();
        let mut child = Command::new(std::env::current_exe().unwrap())
            .args([
                "system_transfer::tests::external_uri_drag_source",
                "--exact",
                "--ignored",
                "--nocapture",
            ])
            .env("JWM_FILE_EXTERNAL_DRAG_SOURCE", &source)
            .env("JWM_FILE_EXTERNAL_DRAG_READY", &ready)
            .stdout(std::process::Stdio::inherit())
            .spawn()
            .unwrap();
        let app = gtk::Application::builder()
            .application_id("org.jwm.Files.ExternalUriDragTarget")
            .flags(gio::ApplicationFlags::NON_UNIQUE)
            .build();
        app.register(None::<&gio::Cancellable>).unwrap();
        crate::open_window(
            &app,
            &target,
            &root,
            &[
                (glib::UserDirectory::Documents, None),
                (glib::UserDirectory::Downloads, None),
            ],
            &crate::copy_ui::CopyBuffer::default(),
        );
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            glib::MainContext::default().block_on(async {
                let deadline = Instant::now() + Duration::from_secs(8);
                while !ready.exists() && Instant::now() < deadline {
                    glib::timeout_future(Duration::from_millis(25)).await;
                }
                assert!(ready.exists());
                let destination_window = app.windows().into_iter().find(|window| window.title().as_deref().is_some_and(|title| title.ends_with("/destination"))).unwrap();
                let drop_label = label_with_text(destination_window.upcast_ref(), crate::drop_copy_ui::TARGET).unwrap();
                while drop_label.width() == 0 && Instant::now() < deadline {
                    glib::timeout_future(Duration::from_millis(25)).await;
                }
                let source_window = xd(&["search", "--onlyvisible", "--name", "^JWM Files External URI Source$"]);
                let target_window = xd(&["search", "--onlyvisible", "--name", "^JWM Files · .*/destination$"]);
                xd(&["windowmove", &source_window, "50", "80"]);
                xd(&["windowmove", &target_window, "650", "50"]);
                glib::timeout_future(Duration::from_millis(200)).await;
                let primary = primary_view(destination_window.upcast_ref()).unwrap();
                let destination = target.join(source.file_name().unwrap());
                let empty_panel = named_widget(destination_window.upcast_ref(), "jwm-files-empty-folder").unwrap();
                let populated = target.join("populated-control.txt");
                for (stage, drop_widget, empty) in [
                    ("drop strip", drop_label.upcast_ref::<gtk::Widget>(), true),
                    ("empty main viewport", primary.upcast_ref(), true),
                    ("populated main viewport", primary.upcast_ref(), false),
                ] {
                    if destination.exists() {
                        std::fs::remove_file(&destination).unwrap();
                    }
                    if !empty {
                        std::fs::write(&populated, b"populated control").unwrap();
                    }
                    let deadline = Instant::now() + Duration::from_secs(5);
                    let ready = || {
                        empty_panel.is_visible() == empty
                            && (empty || label_with_text(primary.upcast_ref(), "populated-control.txt").is_some())
                    };
                    while !ready() && Instant::now() < deadline {
                        glib::timeout_future(Duration::from_millis(25)).await;
                    }
                    assert!(ready(), "{stage} did not reach the requested empty/populated view");
                    let bounds = drop_widget.compute_bounds(&destination_window).unwrap();
                    let (tx, ty) = destination_window.surface_transform();
                    let cx = bounds.x() + bounds.width() / 2.0;
                    let cy = bounds.y() + bounds.height() / 2.0;
                    let x = 650 + (cx - tx as f32).round() as i32;
                    let y = 50 + (cy - ty as f32).round() as i32;
                    let picked = destination_window.pick(cx as f64, cy as f64, gtk::PickFlags::DEFAULT)
                        .map(|widget| format!("{}:{}", widget.type_().name(), widget.widget_name()));
                    eprintln!("external URI {stage}: {bounds:?}, gtk pick {picked:?}, root ({x}, {y})");
                    eprintln!("source X11 geometry: {}", xd(&["getwindowgeometry", "--shell", &source_window]));
                    eprintln!("target X11 geometry: {}", xd(&["getwindowgeometry", "--shell", &target_window]));
                    xd(&["mousemove", "225", "205"]);
                    xd(&["mousedown", "1"]);
                    for step in 1..=12 {
                        let px = 225 + (x - 225) * step / 12;
                        let py = 205 + (y - 205) * step / 12;
                        xd(&["mousemove", &px.to_string(), &py.to_string()]);
                        glib::timeout_future(Duration::from_millis(40)).await;
                    }
                    glib::timeout_future(Duration::from_millis(250)).await;
                    xd(&["mouseup", "1"]);
                    let deadline = Instant::now() + Duration::from_secs(5);
                    while !destination.exists() && Instant::now() < deadline {
                        glib::timeout_future(Duration::from_millis(25)).await;
                    }
                    let bytes = std::fs::read(&destination).unwrap_or_else(|error| {
                        panic!("external URI {stage} did not copy at root ({x}, {y}), GTK pick {picked:?}: {error}")
                    });
                    assert_eq!(bytes, b"external URI exact payload", "{stage} copied the wrong bytes");
                    assert_eq!(std::fs::read(&source).unwrap(), b"external URI exact payload");
                    eprintln!("external URI {stage} copied exact bytes");
                }
                assert_eq!(std::fs::read(&populated).unwrap(), b"populated control");
                println!("GTK4 external URI drag: exact bytes through drop strip, empty viewport and populated viewport, source preserved");
            });
        }));
        for window in app.windows() {
            window.close();
        }
        let _ = child.kill();
        let _ = child.wait();
        let _ = std::fs::remove_dir_all(root);
        result.unwrap();
    }
}

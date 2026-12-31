//! Toolkit-free native windows. Cairo/Pango owns the scene and hit regions;
//! winit owns X11/xdg-shell input, IME and window requests, softbuffer presents.
use crate::{
    app::{App, Effect},
    notes::Notes,
    notes_scope::NotebookScope,
};
use gio::prelude::*;
use jwm_knowledge::notes_member::{NotesMemberVersion, RegisteredNotesRoute};
use std::{
    collections::HashMap,
    ffi::{OsStr, OsString},
    fs,
    num::NonZeroU32,
    os::unix::fs::{FileTypeExt, MetadataExt},
    path::{Path, PathBuf},
    rc::Rc,
    time::{Duration, Instant},
};
use winit::{
    application::ApplicationHandler,
    dpi::{LogicalPosition, LogicalSize},
    event::{ElementState, Ime, MouseButton, MouseScrollDelta, WindowEvent},
    event_loop::{ActiveEventLoop, ControlFlow, EventLoop},
    keyboard::ModifiersState,
    platform::{
        wayland::{EventLoopExtWayland, WindowAttributesExtWayland},
        x11::{EventLoopExtX11, WindowAttributesExtX11},
    },
    window::{CursorIcon, Fullscreen, ResizeDirection, Window, WindowId},
};

enum UserEvent {
    NotesSearchReady(WindowId),
    PreviewReady(WindowId),
    ExcerptLaunchFailed(WindowId),
    #[cfg(feature = "accessibility")]
    Accessibility(accesskit_winit::Event),
}

#[cfg(feature = "accessibility")]
impl From<accesskit_winit::Event> for UserEvent {
    fn from(event: accesskit_winit::Event) -> Self {
        Self::Accessibility(event)
    }
}

type Error = Box<dyn std::error::Error>;
struct NativeWindow {
    #[cfg(feature = "accessibility")]
    accessibility: Option<(
        accesskit_winit::Adapter,
        crate::app::accessibility::Semantics,
    )>,
    surface: softbuffer::Surface<Rc<Window>, Rc<Window>>,
    _context: softbuffer::Context<Rc<Window>>,
    window: Rc<Window>,
    published_title: String,
    app: App,
    preview_wake: crate::worker_wake::Wake,
    mods: ModifiersState,
    canvas: Option<cairo::ImageSurface>,
    last_click: Option<Instant>,
    #[cfg(debug_assertions)]
    last_zoom_present: Option<PictureZoomState>,
}
// Opt-in, private-fixture-only diagnostics. Release builds contain no
// trace path. Record only the exact 1:1 key class and boolean view state;
// never record typed text, paths, titles or unrelated keys.
#[cfg(debug_assertions)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct PictureZoomState {
    fit: bool,
    actual: bool,
    focused: bool,
}
#[cfg(debug_assertions)]
fn picture_zoom_state(app: &App) -> Option<PictureZoomState> {
    static ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    if !*ENABLED.get_or_init(|| {
        std::env::var_os("JWM_PICTURE_ZOOM_TRACE").as_deref() == Some(OsStr::new("1"))
    }) {
        return None;
    }
    let crate::app::Document::Image(viewer) = &app.document else {
        return None;
    };
    Some(PictureZoomState {
        fit: viewer.fit,
        actual: viewer.actual_pixels(),
        focused: app.focused,
    })
}
#[cfg(debug_assertions)]
fn picture_zoom_trace(
    id: WindowId,
    stage: &str,
    state: PictureZoomState,
    flags: Option<(bool, bool, bool, bool, bool)>,
) {
    use std::sync::atomic::{AtomicUsize, Ordering};
    static COUNT: AtomicUsize = AtomicUsize::new(0);
    static START: std::sync::OnceLock<Instant> = std::sync::OnceLock::new();
    // All data is bounded, and no trace changes event routing or redraw.
    // Use the CAS primitives common to the minimum and current Rust
    // versions, rather than the renamed fetch_update/try_update API.
    let mut count = COUNT.load(Ordering::Relaxed);
    loop {
        if count >= 64 {
            return;
        }
        match COUNT.compare_exchange_weak(count, count + 1, Ordering::Relaxed, Ordering::Relaxed) {
            Ok(_) => break,
            Err(observed) => count = observed,
        }
    }
    let elapsed = START.get_or_init(Instant::now).elapsed().as_micros();
    let key = flags.map(|(logical_one, physical_one, synthetic, pressed, mods_empty)|
        format!("logical_one={logical_one} physical_one={physical_one} synthetic={synthetic} pressed={pressed} mods_empty={mods_empty}"));
    eprintln!(
        "JWM_PICTURE_ZOOM window={} stage={stage} us={elapsed} fit={} actual={} focused={} key={}",
        u64::from(id),
        state.fit,
        state.actual,
        state.focused,
        key.as_deref().unwrap_or("none")
    );
}
struct Host {
    proxy: winit::event_loop::EventLoopProxy<UserEvent>,
    id: String,
    theme: crate::theme::ThemeWatcher,
    notes: bool,
    notebook: Option<NotebookScope>,
    initial: Option<OpenRequest>,
    windows: HashMap<WindowId, NativeWindow>,
    clipboard: Option<arboard::Clipboard>,
    failure: Option<String>,
    requests: std::sync::mpsc::Receiver<OpenRequest>,
    files_display: Option<FilesDisplay>,
    picture_reply: Option<crate::picture_capture::CaptureReply>,
    picture_only: bool,
}

#[derive(Default)]
struct OpenRequest {
    paths: Vec<PathBuf>,
    expected: Option<[u8; 56]>,
    registered_route: Option<RegisteredNotesRoute>,
}

enum FilesDisplay {
    X11(OsString),
    Wayland {
        name: OsString,
        runtime: Option<OsString>,
        socket: PathBuf,
        identity: (u64, u64),
    },
}

impl FilesDisplay {
    fn named_wayland() -> Option<Self> {
        let name = std::env::var_os("WAYLAND_DISPLAY").filter(|name| !name.is_empty())?;
        let runtime = std::env::var_os("XDG_RUNTIME_DIR");
        let name_path = Path::new(&name);
        let socket = if name_path.is_absolute() {
            name_path.to_owned()
        } else {
            let directory = Path::new(runtime.as_ref()?);
            if !directory.is_absolute() {
                return None;
            }
            directory.join(name_path)
        };
        let identity = socket_identity(&socket)?;
        Some(Self::Wayland {
            name,
            runtime,
            socket,
            identity,
        })
    }

    fn spawn(&self, id: &str) -> Result<gio::Subprocess, String> {
        let uri = jwm_markdown::references::excerpt_uri(id).ok_or("摘录编号无效。")?;
        let executable = std::env::current_exe()
            .map_err(|error| error.to_string())?
            .with_file_name("jwm-files");
        let launcher = gio::SubprocessLauncher::new(gio::SubprocessFlags::NONE);
        launcher.unsetenv("WAYLAND_SOCKET");
        match self {
            Self::X11(display) => {
                launcher.setenv("GDK_BACKEND", "x11", true);
                launcher.setenv("DISPLAY", display, true);
                launcher.unsetenv("WAYLAND_DISPLAY");
            }
            Self::Wayland {
                name,
                runtime,
                socket,
                identity,
            } => {
                if socket_identity(socket) != Some(*identity) {
                    return Err("当前 Wayland 显示会话已改变，无法打开摘录。".into());
                }
                launcher.setenv("GDK_BACKEND", "wayland", true);
                launcher.setenv("WAYLAND_DISPLAY", name, true);
                launcher.unsetenv("DISPLAY");
                if let Some(runtime) = runtime {
                    launcher.setenv("XDG_RUNTIME_DIR", runtime, true);
                }
            }
        }
        launcher
            .spawn(&[
                executable.as_os_str(),
                OsStr::new("--open-anchor"),
                OsStr::new(&uri),
            ])
            .map_err(|error| format!("无法启动 Files：{error}"))
    }
}

fn socket_identity(socket: &Path) -> Option<(u64, u64)> {
    let metadata = fs::metadata(socket).ok()?;
    metadata
        .file_type()
        .is_socket()
        .then(|| (metadata.dev(), metadata.ino()))
}

pub(crate) fn run(
    id: &str,
    notes: bool,
    mut paths: Vec<PathBuf>,
    notebook: Option<NotebookScope>,
    verification: Option<NotesMemberVersion>,
    registered_route: Option<RegisteredNotesRoute>,
    picture_reply: Option<crate::picture_capture::CaptureReply>,
) -> Result<(), Error> {
    let expected = if let (Some(scope), Some(path)) = (&notebook, paths.first_mut()) {
        *path = scope.member_path(path)?;
        let version = Notes::scoped_member_version(scope, path)?.cache_key_bytes();
        if verification
            .is_some_and(|expected| expected.root != scope.identity() || expected.file != version)
        {
            return Err(
                "The selected notebook or file changed. Refresh Files and open it again.".into(),
            );
        }
        Some(version)
    } else {
        None
    };
    // GApplication supplies desktop activation/single-instance dispatch only;
    // it owns no widgets. Pump its context beside the native event loop.
    let scoped_id = notebook.as_ref().map(|scope| scope.application_id(id));
    let mut flags = gio::ApplicationFlags::HANDLES_OPEN;
    let inherited_wayland = std::env::var_os("WAYLAND_SOCKET").is_some();
    if picture_reply.is_some() || notebook.is_some() && inherited_wayland {
        // The inherited socket number describes this process, not its compositor.
        flags |= gio::ApplicationFlags::NON_UNIQUE;
    }
    let application = gio::Application::new(scoped_id.as_deref().or(Some(id)), flags);
    let (sender, requests) = std::sync::mpsc::channel();
    let activate = sender.clone();
    application.connect_activate(move |_| {
        let _ = activate.send(OpenRequest::default());
    });
    application.connect_open(move |_, files, hint| {
        if scoped_id.is_some() {
            if let ([file], Some((expected, registered_route))) = (files, decode_open_hint(hint))
                && let Some(path) = file.path()
            {
                let _ = sender.send(OpenRequest {
                    paths: vec![path],
                    expected: Some(expected),
                    registered_route,
                });
            }
            return;
        }
        let _ = sender.send(OpenRequest {
            paths: files.iter().filter_map(|file| file.path()).collect(),
            expected: None,
            registered_route: None,
        });
    });
    let registered = application.register(gio::Cancellable::NONE).is_ok();
    if registered && application.is_remote() {
        if paths.is_empty() {
            application.activate();
        } else {
            application.open(
                &paths.iter().map(gio::File::for_path).collect::<Vec<_>>(),
                &expected.map_or_else(String::new, |version| {
                    encode_open_hint(version, registered_route.as_ref())
                }),
            );
        }
        // GApplication queues secondary activation asynchronously. Its normal
        // run loop flushes before returning, but this host drives Winit instead.
        // Do not let this short-lived launcher exit with the request unsent.
        application
            .dbus_connection()
            .ok_or_else(|| std::io::Error::other("secondary activation has no D-Bus connection"))?
            .flush_sync(gio::Cancellable::NONE)?;
        return Ok(());
    }
    // Wayland consumes the inherited descriptor while connecting. A connection
    // made that way does not prove which named socket another app should open.
    let named_wayland = if notes && !inherited_wayland {
        FilesDisplay::named_wayland()
    } else {
        None
    };
    let event_loop = EventLoop::<UserEvent>::with_user_event().build()?;
    let files_display = if !notes {
        None
    } else if event_loop.is_x11() {
        std::env::var_os("DISPLAY")
            .filter(|display| !display.is_empty())
            .map(FilesDisplay::X11)
    } else if event_loop.is_wayland() {
        named_wayland
    } else {
        None
    };
    let mut host = Host {
        proxy: event_loop.create_proxy(),
        id: id.into(),
        theme: crate::theme::ThemeWatcher::start(),
        notes,
        notebook,
        initial: Some(OpenRequest {
            paths,
            expected,
            registered_route,
        }),
        windows: HashMap::new(),
        clipboard: arboard::Clipboard::new().ok(),
        failure: None,
        requests,
        files_display,
        picture_only: picture_reply.is_some(),
        picture_reply,
    };
    event_loop.run_app(&mut host)?;
    if let Some(error) = host.failure {
        return Err(error.into());
    }
    Ok(())
}

const VERSION_HINT: &str = "jwm-notes-file-v1:";

fn encode_version(version: [u8; 56]) -> String {
    use std::fmt::Write as _;
    let mut hint = VERSION_HINT.to_owned();
    for byte in version {
        write!(&mut hint, "{byte:02x}").expect("writing to String cannot fail");
    }
    hint
}

fn decode_version(hint: &str) -> Option<[u8; 56]> {
    let hint = hint.strip_prefix(VERSION_HINT)?;
    if hint.len() != 112 || !hint.is_ascii() {
        return None;
    }
    let mut version = [0; 56];
    for (index, byte) in version.iter_mut().enumerate() {
        *byte = u8::from_str_radix(&hint[index * 2..index * 2 + 2], 16).ok()?;
    }
    Some(version)
}
fn encode_open_hint(version: [u8; 56], route: Option<&RegisteredNotesRoute>) -> String {
    let mut hint = encode_version(version);
    if let Some(route) = route {
        hint.push('|');
        hint.push_str(&route.encode());
    }
    hint
}

fn decode_open_hint(hint: &str) -> Option<([u8; 56], Option<RegisteredNotesRoute>)> {
    match hint.split_once('|') {
        Some((version, route)) => Some((
            decode_version(version)?,
            Some(RegisteredNotesRoute::decode(route)?),
        )),
        None => Some((decode_version(hint)?, None)),
    }
}

fn canonical_note_path(path: &Path) -> PathBuf {
    std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

// A live editor can still own a missing leaf. Resolve its existing parent
// and, for a dangling final symlink, the link target before comparing it.
fn recovery_owner_path(path: &Path) -> PathBuf {
    let mut current = path.to_path_buf();
    for _ in 0..16 {
        if let Ok(canonical) = std::fs::canonicalize(&current) {
            return canonical;
        }
        let Some(parent) = current.parent().filter(|p| !p.as_os_str().is_empty()) else {
            break;
        };
        if let Ok(target) = std::fs::read_link(&current) {
            current = parent.join(target);
            continue;
        }
        if let Some(name) = current.file_name()
            && let Ok(parent) = std::fs::canonicalize(parent)
        {
            return parent.join(name);
        }
        break;
    }
    current
}

fn note_path(native: &NativeWindow) -> Option<PathBuf> {
    match &native.app.document {
        crate::app::Document::Notes(notes) => notes.document.as_ref()?.file.path(),
        crate::app::Document::Image(_) => None,
        crate::app::Document::Media(view) => Some(view.path().to_path_buf()),
    }
}

impl Host {
    fn open_note_owner(&self, canonical: &Path, except: Option<WindowId>) -> Option<&NativeWindow> {
        self.windows.iter().find_map(|(&id, native)| {
            (Some(id) != except
                && note_path(native)
                    .is_some_and(|path| canonical_note_path(&path).as_path() == canonical))
            .then_some(native)
        })
    }

    fn save_as(&mut self, id: WindowId, path: &Path, close: bool) {
        let canonical = canonical_note_path(path);
        let destination_open = self.open_note_owner(&canonical, Some(id)).is_some();
        let Some(native) = self.windows.get_mut(&id) else {
            return;
        };
        let ime_target = native.app.ime_target();
        let should_close = if destination_open {
            native.app.show_error(
                "目标文件已在另一个备忘录窗口中打开。请选择其他文件名，或先关闭该文件。".into(),
            );
            false
        } else {
            // A symlink to the current note is not a separate copy. Select
            // the stamp/etag-checked save explicitly, not a new GIO handle.
            let same_document =
                note_path(native).is_some_and(|path| canonical_note_path(&path) == canonical);
            native.app.write_as(path, close, same_document)
        };
        if should_close {
            self.windows.remove(&id);
        } else {
            native.sync_ime_target(ime_target);
            native.refresh_title_and_redraw();
        }
    }

    fn keep_conflict_copy(&mut self, id: WindowId, revision: u64) {
        let reserved: std::collections::HashSet<_> = self
            .windows
            .iter()
            .filter(|(other, _)| **other != id)
            .filter_map(|(_, window)| note_path(window))
            .map(|path| recovery_owner_path(&path))
            .collect();
        let Some(native) = self.windows.get_mut(&id) else {
            return;
        };
        let ime_target = native.app.ime_target();
        native.app.write_conflict_copy(revision, |path| {
            reserved.contains(&recovery_owner_path(path))
        });
        native.sync_ime_target(ime_target);
        native.refresh_title_and_redraw();
    }

    fn open(
        &mut self,
        event_loop: &ActiveEventLoop,
        notes: bool,
        paths: Vec<PathBuf>,
        expected: Option<[u8; 56]>,
        registered_route: Option<RegisteredNotesRoute>,
    ) -> Result<(), Error> {
        let scoped_version = if let (Some(scope), Some(path)) = (&self.notebook, paths.first()) {
            let version = Notes::scoped_member_version(scope, path)?;
            if expected.is_some_and(|expected| version.cache_key_bytes() != expected) {
                return Err("笔记在启动期间已更改，请重新打开。".into());
            }
            Some(version)
        } else {
            None
        };
        // Focus files already opened in this process rather than split their edits.
        if notes
            && let Some(path) = paths.first()
            && let Some(existing) = self.open_note_owner(&canonical_note_path(path), None)
        {
            existing.window.focus_window();
            if existing.app.sync_import_active() {
                return Ok(());
            }
            let existing_id = existing.window.id();
            if scoped_version.is_some_and(|version| {
                matches!(&existing.app.document, crate::app::Document::Notes(notes) if notes.open_version() != Some(version))
            }) {
                if let Some(window) = self.windows.get_mut(&existing_id) {
                    window.app.show_error("笔记已在窗口中打开，但磁盘版本已改变。请先处理现有编辑内容。".into());
                    window.window.request_redraw();
                }
            } else if let Some(route) = registered_route
                && let Some(window) = self.windows.get_mut(&existing_id)
                && let crate::app::Document::Notes(notes) = &mut window.app.document
                && let Err(error) = notes.bind_registered_route(route)
            {
                window.app.show_error(error);
                window.window.request_redraw();
            }
            return Ok(());
        }
        let mut app = if self.picture_only {
            let Some(reply) = self.picture_reply.take() else {
                return Ok(());
            };
            let [path]: [PathBuf; 1] = paths
                .try_into()
                .map_err(|_| "Picture capture requires one source")?;
            App::new_picture_capture(path, reply)?
        } else {
            match &self.notebook {
                Some(scope) => App::new_scoped(
                    scope.clone(),
                    paths.into_iter().next(),
                    scoped_version.map(|version| version.cache_key_bytes()),
                )?,
                None => App::new(notes, paths)?,
            }
        };
        if let Some(route) = registered_route {
            let crate::app::Document::Notes(notes) = &mut app.document else {
                return Err("Registered note route requires a Notes window".into());
            };
            notes.bind_registered_route(route)?;
        }
        let identity = if notes {
            "org.jwm.Notes"
        } else {
            "org.jwm.ImageViewer"
        };
        let published_title = app.title();
        let attrs = Window::default_attributes()
            .with_title(&published_title)
            .with_inner_size(LogicalSize::new(960., 680.))
            .with_min_inner_size(LogicalSize::new(540., 360.))
            .with_decorations(false);
        let attrs = WindowAttributesExtWayland::with_name(attrs, identity, &self.id);
        let attrs = WindowAttributesExtX11::with_name(attrs, identity, &self.id);
        #[cfg(feature = "accessibility")]
        let attrs = attrs.with_visible(false);
        let window = Rc::new(event_loop.create_window(attrs)?);
        let id = window.id();
        let proxy = self.proxy.clone();
        app.set_search_wake(std::sync::Arc::new(move || {
            let _ = proxy.send_event(UserEvent::NotesSearchReady(id));
        }));
        let proxy = self.proxy.clone();
        let preview_wake: crate::worker_wake::Wake = std::sync::Arc::new(move || {
            let _ = proxy.send_event(UserEvent::PreviewReady(id));
        });
        if let crate::app::Document::Image(viewer) = &mut app.document {
            viewer.install_image_wake(preview_wake.clone());
        }
        #[cfg(feature = "accessibility")]
        let accessibility = Some({
            let adapter = accesskit_winit::Adapter::with_event_loop_proxy(
                event_loop,
                &window,
                self.proxy.clone(),
            );
            window.set_visible(true);
            (adapter, crate::app::accessibility::Semantics::default())
        });
        window.set_ime_allowed(app.ime_target() != 0);
        let context = softbuffer::Context::new(window.clone())?;
        let surface = softbuffer::Surface::new(&context, window.clone())?;
        window.request_redraw();
        self.windows.insert(
            window.id(),
            NativeWindow {
                #[cfg(feature = "accessibility")]
                accessibility,
                surface,
                _context: context,
                window,
                published_title,
                app,
                preview_wake,
                mods: ModifiersState::empty(),
                canvas: None,
                last_click: None,
                #[cfg(debug_assertions)]
                last_zoom_present: None,
            },
        );
        Ok(())
    }
    fn effects(&mut self, event_loop: &ActiveEventLoop, id: WindowId) {
        let Some(native) = self.windows.get_mut(&id) else {
            return;
        };
        let effects = std::mem::take(&mut native.app.effects);
        for effect in effects {
            match effect {
                Effect::OpenNote(path) => {
                    if let Err(error) = self.open(event_loop, true, vec![path], None, None)
                        && let Some(native) = self.windows.get_mut(&id)
                    {
                        native.app.show_error(error.to_string());
                    }
                }
                Effect::OpenResearchExcerpt(excerpt) => {
                    let result = self
                        .files_display
                        .as_ref()
                        .ok_or_else(|| "无法重新连接当前显示会话以打开摘录。".to_owned())
                        .and_then(|display| display.spawn(&excerpt));
                    match result {
                        Ok(child) => {
                            let proxy = self.proxy.clone();
                            child.wait_check_async(gio::Cancellable::NONE, move |result| {
                                if result.is_err() {
                                    let _ = proxy.send_event(UserEvent::ExcerptLaunchFailed(id));
                                }
                            });
                        }
                        Err(error) => {
                            if let Some(native) = self.windows.get_mut(&id) {
                                native.app.show_error(error);
                            }
                        }
                    }
                }
                Effect::SaveAs(path, close) => self.save_as(id, &path, close),
                Effect::KeepConflictCopy(revision) => self.keep_conflict_copy(id, revision),
                Effect::Notebook => {
                    if let Err(error) = self.open(event_loop, true, vec![], None, None) {
                        eprintln!("new notebook: {error}");
                    }
                }
                Effect::Close => {
                    self.windows.remove(&id);
                }
                effect => {
                    if let Some(native) = self.windows.get(&id) {
                        match effect {
                            Effect::Minimize => native.window.set_minimized(true),
                            Effect::Maximize => {
                                native.window.set_maximized(!native.window.is_maximized())
                            }
                            Effect::Fullscreen => native.window.set_fullscreen(
                                if native.window.fullscreen().is_some() {
                                    None
                                } else {
                                    Some(Fullscreen::Borderless(None))
                                },
                            ),
                            Effect::LeaveFullscreen => native.window.set_fullscreen(None),
                            _ => (),
                        }
                    }
                }
            }
        }
        if self.windows.is_empty() {
            event_loop.exit();
        }
    }
}
impl Host {
    #[cfg(feature = "accessibility")]
    fn accessibility_event(&mut self, event_loop: &ActiveEventLoop, event: accesskit_winit::Event) {
        use accesskit_winit::WindowEvent as AccessibilityEvent;
        let id = event.window_id;
        let Some(native) = self.windows.get_mut(&id) else {
            return;
        };
        let Some((_, semantics)) = &mut native.accessibility else {
            return;
        };
        match event.window_event {
            AccessibilityEvent::InitialTreeRequested => {
                semantics.reset();
                native.update_accessibility();
                native.window.request_redraw();
                return;
            }
            AccessibilityEvent::AccessibilityDeactivated => {
                semantics.reset();
                return;
            }
            AccessibilityEvent::ActionRequested(action) => {
                let ime_target = native.app.ime_target();
                if !semantics.action(&mut native.app, action) {
                    return;
                }
                native.sync_ime_target(ime_target);
                native.refresh_title_and_redraw();
            }
        }
        self.effects(event_loop, id);
    }
}
impl ApplicationHandler<UserEvent> for Host {
    fn user_event(&mut self, _event_loop: &ActiveEventLoop, event: UserEvent) {
        match event {
            UserEvent::NotesSearchReady(id) => {
                if let Some(native) = self.windows.get_mut(&id)
                    && native.app.poll_search()
                {
                    native.app.apply_knowledge_clipboard(&mut self.clipboard);
                    native.refresh_title_and_redraw();
                }
            }
            UserEvent::PreviewReady(id) => {
                // Only the current view owns a result receiver. Old events
                // carry no pixels and cannot replace a newer preview.
                if let Some(native) = self.windows.get_mut(&id) {
                    native.poll_app(&mut self.clipboard);
                }
            }
            UserEvent::ExcerptLaunchFailed(id) => {
                if let Some(native) = self.windows.get_mut(&id) {
                    native.app.show_error("Files 无法打开知识摘录。".into());
                    native.window.request_redraw();
                }
            }
            #[cfg(feature = "accessibility")]
            UserEvent::Accessibility(event) => self.accessibility_event(_event_loop, event),
        }
    }

    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        let Some(OpenRequest {
            paths,
            expected,
            registered_route,
        }) = self.initial.take()
        else {
            return;
        };
        if self.notes && !paths.is_empty() {
            for path in paths {
                if let Err(error) = self.open(
                    event_loop,
                    true,
                    vec![path],
                    expected,
                    registered_route.clone(),
                ) {
                    self.failure = Some(error.to_string());
                }
            }
        } else if let Err(error) =
            self.open(event_loop, self.notes, paths, expected, registered_route)
        {
            self.failure = Some(error.to_string());
        }
        if self.windows.is_empty() {
            event_loop.exit();
        }
    }
    fn window_event(&mut self, event_loop: &ActiveEventLoop, id: WindowId, event: WindowEvent) {
        let Some(native) = self.windows.get_mut(&id) else {
            return;
        };
        #[cfg(feature = "accessibility")]
        if let Some((adapter, _)) = &mut native.accessibility {
            adapter.process_event(&native.window, &event);
        }
        let ime_target = native.app.ime_target();
        #[cfg(debug_assertions)]
        let zoom_key = if let WindowEvent::KeyboardInput {
            event,
            is_synthetic,
            ..
        } = &event
        {
            use winit::keyboard::{Key, KeyCode, PhysicalKey};
            let logical = matches!(&event.logical_key, Key::Character(key) if key == "1");
            let physical = matches!(
                event.physical_key,
                PhysicalKey::Code(KeyCode::Digit1 | KeyCode::Numpad1)
            );
            if (logical || physical)
                && let Some(state) = picture_zoom_state(&native.app)
            {
                let flags = (
                    logical,
                    physical,
                    *is_synthetic,
                    event.state == ElementState::Pressed,
                    native.mods.is_empty(),
                );
                picture_zoom_trace(id, "key-before", state, Some(flags));
                Some(flags)
            } else {
                None
            }
        } else {
            None
        };
        match event {
            WindowEvent::CloseRequested => native.app.close(),
            WindowEvent::ModifiersChanged(mods) => native.mods = mods.state(),
            WindowEvent::Focused(focused) => {
                native.app.focused = focused;
                if !focused {
                    native.app.release();
                    native.app.clear_preedit();
                }
            }
            WindowEvent::Resized(_) | WindowEvent::ScaleFactorChanged { .. } => (),
            WindowEvent::CursorMoved { position, .. } => {
                let position = position.to_logical::<f64>(native.window.scale_factor());
                let redraw = native.app.motion(position.x, position.y);
                native.window.set_cursor(
                    native
                        .resize_direction()
                        .map(CursorIcon::from)
                        .unwrap_or_else(|| native.app.cursor_icon()),
                );
                if !redraw {
                    return;
                }
            }
            WindowEvent::CursorLeft { .. } => {
                if native.app.pointer_left() {
                    native.window.request_redraw();
                }
                return;
            }
            WindowEvent::MouseInput {
                state,
                button: MouseButton::Left,
                ..
            } => {
                if state == ElementState::Pressed {
                    if let Some(direction) = native.resize_direction() {
                        let _ = native.window.drag_resize_window(direction);
                    } else if native.app.press(native.mods) {
                        if native
                            .last_click
                            .is_some_and(|t| t.elapsed() < Duration::from_millis(350))
                        {
                            native.window.set_maximized(!native.window.is_maximized());
                            native.last_click = None;
                        } else {
                            native.last_click = Some(Instant::now());
                            let _ = native.window.drag_window();
                        }
                    }
                } else {
                    native.app.release();
                }
            }
            WindowEvent::MouseInput {
                state: ElementState::Pressed,
                button: MouseButton::Right,
                ..
            } if native.app.pointer.1 < crate::ui::header() => {
                native.window.show_window_menu(LogicalPosition::new(
                    native.app.pointer.0,
                    native.app.pointer.1,
                ));
            }
            WindowEvent::MouseWheel { delta, .. } => {
                let axes = match delta {
                    MouseScrollDelta::LineDelta(x, y) => (f64::from(x), f64::from(y)),
                    MouseScrollDelta::PixelDelta(p) => {
                        let p = p.to_logical::<f64>(native.window.scale_factor());
                        (p.x / 36., p.y / 36.)
                    }
                };
                native.app.scroll(axes, native.mods);
            }
            WindowEvent::KeyboardInput {
                event,
                is_synthetic: false,
                ..
            } if event.state == ElementState::Pressed => {
                native.app.key(&event, native.mods, &mut self.clipboard);
                #[cfg(debug_assertions)]
                if let Some(flags) = zoom_key
                    && let Some(state) = picture_zoom_state(&native.app)
                {
                    picture_zoom_trace(id, "key-after", state, Some(flags));
                }
            }
            WindowEvent::Ime(Ime::Commit(text)) => native.app.ime(text, true),
            WindowEvent::Ime(Ime::Preedit(text, _)) => native.app.ime(text, false),
            WindowEvent::Ime(Ime::Disabled) => native.app.clear_preedit(),
            WindowEvent::DroppedFile(path) => native.app.dropped(path),
            WindowEvent::RedrawRequested => {
                if let Err(error) = native.draw() {
                    eprintln!("native app rendering failed: {error}");
                    self.failure = Some(error.to_string());
                    event_loop.exit();
                }
                return;
            }
            _ => return,
        }
        native.sync_ime_target(ime_target);
        native.refresh_title_and_redraw();
        self.effects(event_loop, id);
    }
    fn about_to_wait(&mut self, event_loop: &ActiveEventLoop) {
        if let Some(theme) = self.theme.take()
            && crate::ui::apply_theme(theme)
        {
            for native in self.windows.values() {
                native.window.request_redraw();
            }
        }
        let context = gio::glib::MainContext::default();
        for _ in 0..16 {
            if !context.pending() {
                break;
            }
            context.iteration(false);
        }
        while let Ok(OpenRequest {
            paths,
            expected,
            registered_route,
        }) = self.requests.try_recv()
        {
            let notes = self.notes;
            if paths.is_empty() && let Some(native) = self.windows.values().find(|native| {
                !notes
                    || matches!(&native.app.document, crate::app::Document::Notes(n) if n.managed)
            }) {
                if let Some(scope) = &self.notebook
                    && let Err(error) = scope.verify()
                {
                    if let Some(native) = self.windows.values_mut().next() {
                        native.app.show_error(error);
                        native.window.request_redraw();
                    }
                    continue;
                }
                native.window.focus_window();
                continue;
            }
            // An empty Notes launch means the managed notebook, not an
            // arbitrary standalone editor in the same GApplication process.
            let groups = if notes && !paths.is_empty() {
                paths.into_iter().map(|p| vec![p]).collect()
            } else {
                vec![paths]
            };
            for paths in groups {
                if let Err(error) =
                    self.open(event_loop, notes, paths, expected, registered_route.clone())
                    && let Some(native) = self.windows.values_mut().next()
                {
                    native.app.show_error(error.to_string());
                    native.window.request_redraw();
                }
            }
        }
        let mut loading = false;
        for native in self.windows.values_mut() {
            native.poll_app(&mut self.clipboard);
            loading |= native.app.loading();
        }
        event_loop.set_control_flow(ControlFlow::WaitUntil(
            Instant::now() + Duration::from_millis(if loading { 25 } else { 100 }),
        ));
    }
}
// Winit forwards even identical titles to the display server. A hover
// change or a cursor blink can redraw without renaming the window.
fn changed_title(published: &mut String, next: String) -> Option<&str> {
    if *published == next {
        return None;
    }
    *published = next;
    Some(published)
}

impl NativeWindow {
    fn refresh_title_and_redraw(&mut self) {
        if let Some(title) = changed_title(&mut self.published_title, self.app.title()) {
            self.window.set_title(title);
        }
        self.window.request_redraw();
    }

    fn poll_app(&mut self, clipboard: &mut Option<arboard::Clipboard>) {
        // A new note or attachment may replace both preview workers.
        // Register before polling to cover completion during this tick.
        self.app.install_preview_wake(&self.preview_wake);
        let ime_target = self.app.ime_target();
        #[cfg(debug_assertions)]
        let before_zoom_tick = picture_zoom_state(&self.app);
        if self.app.tick() {
            // The timer may consume a copy result before its wake event.
            // Publish the staged link on either polling path.
            self.app.apply_knowledge_clipboard(clipboard);
            self.sync_ime_target(ime_target);
            self.refresh_title_and_redraw();
        }
        #[cfg(debug_assertions)]
        if let Some(state) = picture_zoom_state(&self.app)
            && before_zoom_tick
                .is_some_and(|before| before.fit != state.fit || before.actual != state.actual)
        {
            picture_zoom_trace(self.window.id(), "tick-changed", state, None);
        }
    }

    fn sync_ime_target(&mut self, ime_target: u8) {
        if self.app.ime_target() != ime_target {
            // Internal focus changes must end the old composition before a
            // different editor/path field begins receiving committed text.
            self.app.clear_preedit();
            self.window.set_ime_allowed(false);
            if self.app.ime_target() != 0 {
                self.window.set_ime_allowed(true);
            }
        }
    }
    #[cfg(feature = "accessibility")]
    fn update_accessibility(&mut self) {
        if let Some((adapter, semantics)) = &mut self.accessibility {
            let scale = self.window.scale_factor();
            adapter.update_if_active(|| semantics.update(&self.app, scale));
        }
    }

    fn resize_direction(&self) -> Option<ResizeDirection> {
        let (x, y) = self.app.pointer;
        let (w, h) = self.app.size;
        match (x < 5., x >= w - 5., y < 5., y >= h - 5.) {
            (true, _, true, _) => Some(ResizeDirection::NorthWest),
            (_, true, true, _) => Some(ResizeDirection::NorthEast),
            (true, _, _, true) => Some(ResizeDirection::SouthWest),
            (_, true, _, true) => Some(ResizeDirection::SouthEast),
            (true, _, _, _) => Some(ResizeDirection::West),
            (_, true, _, _) => Some(ResizeDirection::East),
            (_, _, true, _) => Some(ResizeDirection::North),
            (_, _, _, true) => Some(ResizeDirection::South),
            _ => None,
        }
        // is_maximized reads a window property synchronously on X11. Only
        // a pointer on a resize edge needs the current window state.
        .filter(|_| self.window.fullscreen().is_none() && !self.window.is_maximized())
    }
    fn draw(&mut self) -> Result<(), Error> {
        let size = self.window.inner_size();
        let (Some(w), Some(h)) = (NonZeroU32::new(size.width), NonZeroU32::new(size.height)) else {
            return Ok(());
        };
        // Winit supplies physical sizes, while the entire scene/input uses logical
        // coordinates. The Cairo device scale keeps both aligned on HiDPI.
        if self
            .canvas
            .as_ref()
            .is_none_or(|c| c.width() != size.width as i32 || c.height() != size.height as i32)
        {
            self.canvas = Some(cairo::ImageSurface::create(
                cairo::Format::Rgb24,
                size.width as i32,
                size.height as i32,
            )?);
        }
        let scale = self.window.scale_factor();
        let canvas = self.canvas.as_mut().unwrap();
        canvas.set_device_scale(scale, scale);
        {
            let cr = cairo::Context::new(&*canvas)?;
            self.app.draw(
                &cr,
                size.width as f64 / scale,
                size.height as f64 / scale,
                self.window.is_maximized(),
            );
        }
        canvas.flush();
        self.surface.resize(w, h)?;
        let stride = canvas.stride() as usize;
        let data = canvas.data()?;
        let mut buffer = self.surface.buffer_mut()?;
        for (row, destination) in data
            .chunks_exact(stride)
            .zip(buffer.chunks_exact_mut(size.width as usize))
        {
            for (pixel, out) in row.as_chunks::<4>().0.iter().zip(destination) {
                *out = u32::from_ne_bytes(*pixel) & 0x00ff_ffff;
            }
        }
        self.window.pre_present_notify();
        buffer.present()?;
        #[cfg(debug_assertions)]
        if let Some(state) = picture_zoom_state(&self.app)
            && self.last_zoom_present != Some(state)
        {
            self.last_zoom_present = Some(state);
            picture_zoom_trace(self.window.id(), "presented", state, None);
        }
        #[cfg(feature = "accessibility")]
        {
            drop(data);
            self.update_accessibility();
        }
        let (x, y) = self.app.ime_position();
        self.window
            .set_ime_cursor_area(LogicalPosition::new(x, y), LogicalSize::new(2., 20.));
        Ok(())
    }
}

#[test]
fn title_updates_are_local_to_each_window_and_include_save_state() {
    let saved = "文稿.txt — JWM 备忘录";
    let dirty = "• 文稿.txt — JWM 备忘录";
    let mut first = saved.to_owned();
    let mut second = saved.to_owned();
    for _ in 0..120 {
        assert_eq!(changed_title(&mut first, saved.into()), None);
    }
    assert_eq!(changed_title(&mut first, dirty.into()), Some(dirty));
    assert_eq!(changed_title(&mut first, dirty.into()), None);
    assert_eq!(changed_title(&mut second, dirty.into()), Some(dirty));
    assert_eq!(changed_title(&mut first, saved.into()), Some(saved));
    assert_eq!(changed_title(&mut second, dirty.into()), None);
}

#[cfg(test)]
mod files_display_tests {
    use super::*;
    use std::os::unix::net::UnixListener;

    #[test]
    fn registered_open_hint_roundtrips_and_rejects_invalid_route() {
        let version = [7; 56];
        let route = RegisteredNotesRoute::decode(
            "jwm-notes-route-v1:12/7:0123456789abcdef0123456789abcdef",
        )
        .unwrap();
        assert_eq!(
            decode_open_hint(&encode_open_hint(version, Some(&route))),
            Some((version, Some(route)))
        );
        assert_eq!(
            decode_open_hint(&encode_open_hint(version, None)),
            Some((version, None))
        );
        assert!(decode_open_hint(&format!("{}|invalid", encode_version(version))).is_none());
    }

    #[test]
    fn refuses_renamed_wayland_socket_after_display_capture() {
        let directory =
            std::env::temp_dir().join(format!("jwm-notes-display-{}", std::process::id()));
        fs::create_dir(&directory).unwrap();
        let socket = directory.join("wayland-0");
        let original = UnixListener::bind(&socket).unwrap();
        let display = FilesDisplay::Wayland {
            name: "wayland-0".into(),
            runtime: Some(directory.as_os_str().to_owned()),
            identity: socket_identity(&socket).unwrap(),
            socket: socket.clone(),
        };
        fs::rename(&socket, directory.join("original")).unwrap();
        let replacement = UnixListener::bind(&socket).unwrap();
        let error = display
            .spawn("0123456789abcdef0123456789abcdef")
            .unwrap_err();
        assert_eq!(error, "当前 Wayland 显示会话已改变，无法打开摘录。");
        drop((original, replacement));
        fs::remove_dir_all(directory).unwrap();
    }
}

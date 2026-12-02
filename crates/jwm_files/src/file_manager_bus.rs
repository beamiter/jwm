//! FileManager1 requests from the JWM session or a reversible explicit activation.
use crate::{
    device_release,
    native_path::{BUS_URI_LIMIT, local_file_uri},
    reveal_windows,
};
use gtk4 as gtk;
use gtk4::{gio, glib, prelude::*};
use std::{
    cell::{Cell, RefCell},
    collections::{BTreeMap, BTreeSet},
    ffi::OsString,
    os::unix::fs::MetadataExt,
    path::PathBuf,
    rc::Rc,
    sync::Arc,
    time::{Duration, Instant},
};

const NAME: &str = "org.freedesktop.FileManager1";
const PATH: &str = "/org/freedesktop/FileManager1";
const CONTROL_NAME: &str = "org.jwm.Files.DefaultService";
const SESSION_NAME: &str = "org.jwm.Files.SessionService";
const CONTROL_XML: &str =
    "<node><interface name='org.jwm.Files.Service'><method name='Release'/></interface></node>";
const MAX_STARTUP_BYTES: usize = 1024;
const REVEAL_TIMEOUT: Duration = Duration::from_secs(6);
const XML: &str = "<node><interface name='org.freedesktop.FileManager1'> <method name='ShowFolders'><arg type='as' name='URIs' direction='in'/> <arg type='s' name='StartupId' direction='in'/></method> <method name='ShowItems'><arg type='as' name='URIs' direction='in'/><arg type='s' name='StartupId' direction='in'/></method> <method name='ShowItemProperties'><arg type='as' name='URIs' direction='in'/><arg type='s' name='StartupId' direction='in'/></method></interface></node>";

#[derive(Clone, Eq, PartialEq)]
pub(super) struct JwmSession {
    pid: u32,
    stat: PathBuf,
    started: u64,
}

impl JwmSession {
    pub(super) fn new(pid: u32) -> Option<Self> {
        let desktop = std::env::var("XDG_CURRENT_DESKTOP").ok()?;
        if !desktop
            .split(':')
            .find(|entry| !entry.is_empty())
            .is_some_and(|entry| entry.eq_ignore_ascii_case("jwm"))
            || std::env::var_os("DBUS_SESSION_BUS_ADDRESS")
                .is_some_and(|address| address.is_empty())
        {
            return None;
        }
        Self::from_pid(pid)
    }

    fn from_pid(pid: u32) -> Option<Self> {
        if pid < 2 {
            return None;
        }
        let stat = PathBuf::from(format!("/proc/{pid}/stat"));
        if std::fs::metadata(&stat).ok()?.uid() != std::fs::metadata("/proc/self").ok()?.uid() {
            return None;
        }
        let started = Self::start_time(&stat)?;
        Some(Self { pid, stat, started })
    }

    pub(super) fn wire_identity(&self) -> (u32, u64) {
        (self.pid, self.started)
    }

    /// Verify a forwarded sender's previously observed process identity.
    /// The primary may have started before its caller's desktop environment.
    pub(super) fn from_wire(pid: u32, started: u64) -> Option<Self> {
        Self::from_pid(pid).filter(|session| session.started == started)
    }

    fn start_time(path: &std::path::Path) -> Option<u64> {
        let stat = std::fs::read(path).ok()?;
        // The process name may itself contain spaces or parentheses. The
        // final closing parenthesis precedes the one-byte process state.
        let close = stat.iter().rposition(|byte| *byte == b')')?;
        let mut fields = stat[close + 1..]
            .split(|byte| byte.is_ascii_whitespace())
            .filter(|field| !field.is_empty());
        if matches!(fields.next()?, b"Z" | b"X" | b"x") {
            return None;
        }
        // State was field 3. Field 22 is the start tick, stable across exec.
        std::str::from_utf8(fields.nth(18)?).ok()?.parse().ok()
    }

    fn alive(&self) -> bool {
        Self::start_time(&self.stat) == Some(self.started)
    }
}

fn native_folders(values: &[String], limit: usize) -> Result<Vec<PathBuf>, &'static str> {
    if values.is_empty() || values.len() > limit {
        return Err("expected a bounded nonempty list of local file URIs");
    }
    let mut paths = Vec::new();
    let mut seen = BTreeSet::new();
    for value in values {
        let path = local_file_uri(value, BUS_URI_LIMIT)?;
        if seen.insert(path.clone()) {
            paths.push(path);
        }
    }
    Ok(paths)
}

fn request_paths(
    parameters: &glib::Variant,
    limit: usize,
) -> Result<(Vec<PathBuf>, String), &'static str> {
    // Bound the serialized size before copying any untrusted strings into Rust.
    if parameters.size() > (BUS_URI_LIMIT + 16) * limit + MAX_STARTUP_BYTES + 32 {
        return Err("folder request exceeds the maximum size");
    }
    let (values, startup) = parameters
        .get::<(Vec<String>, String)>()
        .ok_or("expected folder URI list and startup ID")?;
    if startup.len() > MAX_STARTUP_BYTES || startup.chars().any(char::is_control) {
        return Err("startup ID is too large or contains control characters");
    }
    native_folders(&values, limit).map(|paths| (paths, startup))
}

struct ItemGroup {
    parent: PathBuf,
    names: Vec<OsString>,
}

fn group_items(paths: Vec<PathBuf>) -> Result<Vec<ItemGroup>, &'static str> {
    let mut groups = Vec::<ItemGroup>::new();
    let mut parents = BTreeMap::<PathBuf, usize>::new();
    for path in paths {
        let parent = path
            .parent()
            .ok_or("ShowItems requires items other than the filesystem root")?;
        let name = path
            .file_name()
            .ok_or("ShowItems requires items other than the filesystem root")?;
        let index = match parents.get(parent) {
            Some(index) => *index,
            None => {
                if groups.len() >= crate::WINDOW_LIMIT {
                    return Err("ShowItems supports up to eight distinct parent folders");
                }
                let index = groups.len();
                parents.insert(parent.to_path_buf(), index);
                groups.push(ItemGroup {
                    parent: parent.to_path_buf(),
                    names: Vec::new(),
                });
                index
            }
        };
        groups[index].names.push(name.to_owned());
    }
    Ok(groups)
}

struct ItemReplies {
    invocation: Option<gio::DBusMethodInvocation>,
    remaining: usize,
    failure: Option<&'static str>,
    timeout: Option<glib::SourceId>,
}

fn complete_item_group(shared: &Rc<RefCell<ItemReplies>>, result: Result<(), &'static str>) {
    let (invocation, failure, timeout) = {
        let mut replies = shared.borrow_mut();
        if replies.invocation.is_none() {
            return;
        }
        if let Err(reason) = result {
            replies.failure.get_or_insert(reason);
        }
        replies.remaining -= 1;
        if replies.remaining != 0 {
            return;
        }
        (
            replies.invocation.take(),
            replies.failure.take(),
            replies.timeout.take(),
        )
    };
    if let Some(timeout) = timeout {
        timeout.remove();
    }
    if let Some(invocation) = invocation {
        if let Some(reason) = failure {
            invocation.return_dbus_error("org.freedesktop.DBus.Error.Failed", reason);
        } else {
            invocation.return_value(Some(&().to_variant()));
        }
    }
}

fn present_new_windows(app: &gtk::Application, previous: &[gtk::Window], startup: &str) {
    if startup.is_empty() {
        return;
    }
    for window in app
        .windows()
        .into_iter()
        .filter(|window| !previous.contains(window))
    {
        window.set_startup_id(startup);
        window.present();
    }
}

#[derive(Default)]
struct Binding {
    stopped: Cell<bool>,
    owns: Cell<bool>,
    object: RefCell<Option<(gio::DBusConnection, gio::RegistrationId)>>,
    owner: RefCell<Option<gio::OwnerId>>,
    control_owner: RefCell<Option<gio::OwnerId>>,
    control_object: RefCell<Option<(gio::DBusConnection, gio::RegistrationId)>>,
    hold: RefCell<Option<gio::ApplicationHoldGuard>>,
    watch: RefCell<Option<glib::SourceId>>,
    property_requests: Cell<usize>,
}

impl Binding {
    fn stop(&self) {
        if self.stopped.replace(true) {
            return;
        }
        self.owns.set(false);
        if let Some(watch) = self.watch.take() {
            watch.remove();
        }
        if let Some(owner) = self.owner.take() {
            gio::bus_unown_name(owner);
        }
        self.remove_object();
        if let Some(owner) = self.control_owner.take() {
            gio::bus_unown_name(owner);
        }
        if let Some((connection, object)) = self.control_object.take() {
            let _ = connection.unregister_object(object);
        }
        self.hold.take();
    }

    fn remove_object(&self) {
        if let Some((connection, object)) = self.object.take() {
            let _ = connection.unregister_object(object);
        }
    }
}

fn show_item_properties(
    app: &gtk::Application,
    binding: &Rc<Binding>,
    paths: Vec<PathBuf>,
    startup: String,
    invocation: gio::DBusMethodInvocation,
    operations: Arc<crate::copy_operations::Client>,
) {
    if paths.iter().any(|path| device_release::is_preparing(path)) {
        invocation.return_dbus_error(
            "org.freedesktop.DBus.Error.Failed",
            "A requested item is on a device being detached",
        );
        return;
    }
    let reserved = binding.property_requests.get() + 1;
    if !crate::properties_ui::has_room(app, reserved) {
        invocation.return_dbus_error(
            "org.freedesktop.DBus.Error.LimitsExceeded",
            "Too many properties windows",
        );
        return;
    }
    binding.property_requests.set(reserved);
    let (app, binding) = (app.downgrade(), Rc::downgrade(binding));
    glib::spawn_future_local(async move {
        let read =
            glib::future_with_timeout(REVEAL_TIMEOUT, crate::properties_ui::read_properties(paths))
                .await;
        let binding = binding.upgrade();
        if let Some(binding) = &binding {
            binding
                .property_requests
                .set(binding.property_requests.get() - 1);
        }
        let Some(app) = app
            .upgrade()
            .filter(|_| binding.is_some_and(|binding| binding.owns.get()))
        else {
            invocation.return_dbus_error(
                "org.freedesktop.DBus.Error.Failed",
                "JWM Files no longer owns this service",
            );
            return;
        };
        let items = match read {
            Ok(Ok(items)) => items,
            Ok(Err((path, error))) => {
                let path = crate::trash_ui::display_path(path.as_os_str());
                invocation.return_dbus_error(
                    "org.freedesktop.DBus.Error.Failed",
                    &format!("Cannot read properties for {path}: {error}"),
                );
                return;
            }
            Err(_) => {
                invocation.return_dbus_error(
                    "org.freedesktop.DBus.Error.TimedOut",
                    "The requested properties could not all be read in time",
                );
                return;
            }
        };
        if items
            .iter()
            .any(|(path, _)| device_release::is_preparing(path))
        {
            invocation.return_dbus_error(
                "org.freedesktop.DBus.Error.Failed",
                "A requested item is on a device being detached",
            );
            return;
        }
        let previous = app.windows();
        let parent = app
            .active_window()
            .filter(|window| window.is::<gtk::ApplicationWindow>());
        if !crate::properties_ui::show_resolved(&app, parent.as_ref(), items, operations) {
            invocation.return_dbus_error(
                "org.freedesktop.DBus.Error.LimitsExceeded",
                "Too many properties windows",
            );
            return;
        }
        present_new_windows(&app, &previous, &startup);
        invocation.return_value(Some(&().to_variant()));
    });
}

/// Browser-owned session service. Releasing it leaves browser windows alive
/// and permits another validated session bootstrap in the same application.
pub(super) struct SessionController {
    binding: Rc<Binding>,
    session: JwmSession,
}

impl SessionController {
    pub(super) fn is_active(&self) -> bool {
        !self.binding.stopped.get() && self.session.alive()
    }

    pub(super) fn matches_session(&self, session: &JwmSession) -> bool {
        &self.session == session
    }
}

impl Drop for SessionController {
    fn drop(&mut self) {
        self.binding.stop();
    }
}

pub(super) fn start_session(
    app: &gtk::Application,
    copy_buffer: crate::copy_ui::CopyBuffer,
    home: PathBuf,
    special: Vec<(glib::UserDirectory, Option<PathBuf>)>,
    session: JwmSession,
) -> SessionController {
    let binding = start_binding(
        app,
        copy_buffer,
        home,
        special,
        false,
        Some(session.clone()),
    );
    SessionController { binding, session }
}

pub(super) fn install(
    app: &gtk::Application,
    copy_buffer: crate::copy_ui::CopyBuffer,
    home: PathBuf,
    special: Vec<(glib::UserDirectory, Option<PathBuf>)>,
    activated: bool,
) {
    let binding = start_binding(app, copy_buffer, home, special, activated, None);
    app.connect_shutdown(move |_| binding.stop());
}

fn start_binding(
    app: &gtk::Application,
    copy_buffer: crate::copy_ui::CopyBuffer,
    home: PathBuf,
    special: Vec<(glib::UserDirectory, Option<PathBuf>)>,
    activated: bool,
    session: Option<JwmSession>,
) -> Rc<Binding> {
    let binding = Rc::new(Binding::default());
    let queued = session.is_some();
    if activated || queued {
        binding.hold.replace(Some(app.hold()));
    }
    if activated {
        let weak = Rc::downgrade(&binding);
        let lost = weak.clone();
        let owner = gio::bus_own_name(
            gio::BusType::Session,
            CONTROL_NAME,
            gio::BusNameOwnerFlags::DO_NOT_QUEUE,
            move |connection, _| {
                let Some(binding) = weak.upgrade().filter(|binding| !binding.stopped.get()) else {
                    return;
                };
                let Ok(node) = gio::DBusNodeInfo::for_xml(CONTROL_XML) else {
                    return;
                };
                let Some(interface) = node.lookup_interface("org.jwm.Files.Service") else {
                    return;
                };
                let weak = Rc::downgrade(&binding);
                let registration = connection
                    .register_object(PATH, &interface)
                    .method_call(move |_, _, _, _, method, _, invocation| {
                        if method == "Release" {
                            invocation.return_value(Some(&().to_variant()));
                            if let Some(binding) = weak.upgrade() {
                                binding.stop();
                            }
                        }
                    })
                    .build();
                match registration {
                    Ok(object) => {
                        binding.control_object.replace(Some((connection, object)));
                    }
                    Err(error) => {
                        eprintln!("FileManager1 release endpoint unavailable: {error}");
                        binding.stop();
                    }
                }
            },
            |_, _| {},
            move |_, _| {
                if let Some(binding) = lost.upgrade() {
                    binding.stop();
                }
            },
        );
        binding.control_owner.replace(Some(owner));
    }
    let app_weak = app.downgrade();
    let bus_acquired = {
        let binding = Rc::downgrade(&binding);
        move |connection: gio::DBusConnection, _: &str| {
            let Some(activation) = binding.upgrade().filter(|binding| !binding.stopped.get())
            else {
                return;
            };
            let Ok(node) = gio::DBusNodeInfo::for_xml(XML) else {
                return;
            };
            let Some(interface) = node.lookup_interface(NAME) else {
                return;
            };
            let (binding, app_weak, home, special, copy_buffer) = (
                binding.clone(),
                app_weak.clone(),
                home.clone(),
                special.clone(),
                copy_buffer.clone(),
            );
            let registration = connection
                .register_object(PATH, &interface)
                .method_call(move |_, _, _, _, method, parameters, invocation| {
                    let Some(app) = app_weak.upgrade() else {
                        invocation.return_dbus_error(
                            "org.freedesktop.DBus.Error.Failed",
                            "JWM Files is closing",
                        );
                        return;
                    };
                    let Some(active) = binding.upgrade().filter(|binding| binding.owns.get())
                    else {
                        invocation.return_dbus_error(
                            "org.freedesktop.DBus.Error.Failed",
                            "JWM Files does not own this service",
                        );
                        return;
                    };
                    let limit = if method == "ShowItems" {
                        jwm_file_core::COPY_BATCH_LIMIT
                    } else {
                        crate::WINDOW_LIMIT
                    };
                    let paths = request_paths(&parameters, limit);
                    let (paths, startup) = match paths {
                        Ok(paths) => paths,
                        Err(reason) => {
                            invocation.return_dbus_error(
                                "org.freedesktop.DBus.Error.InvalidArgs",
                                reason,
                            );
                            return;
                        }
                    };
                    if method == "ShowItemProperties" {
                        show_item_properties(
                            &app,
                            &active,
                            paths,
                            startup,
                            invocation,
                            copy_buffer.operations(&home),
                        );
                        return;
                    }
                    let previous_windows = app.windows();
                    if method == "ShowItems" {
                        let groups = match group_items(paths) {
                            Ok(groups) => groups,
                            Err(reason) => {
                                invocation.return_dbus_error(
                                    "org.freedesktop.DBus.Error.InvalidArgs",
                                    reason,
                                );
                                return;
                            }
                        };
                        if groups
                            .iter()
                            .any(|group| device_release::is_preparing(&group.parent))
                        {
                            invocation.return_dbus_error(
                                "org.freedesktop.DBus.Error.Failed",
                                "A requested folder is on a device being detached",
                            );
                            return;
                        }
                        let parents = groups
                            .iter()
                            .map(|group| group.parent.as_path())
                            .collect::<Vec<_>>();
                        let targets = reveal_windows::find_items(&app, &parents);
                        let new_count = targets.iter().filter(|target| target.is_none()).count();
                        if crate::browser_window_count(&app) + new_count > crate::WINDOW_LIMIT {
                            invocation.return_dbus_error(
                                "org.freedesktop.DBus.Error.LimitsExceeded",
                                "Too many file windows",
                            );
                            return;
                        }
                        let expires = Instant::now() + REVEAL_TIMEOUT;
                        let replies = Rc::new(RefCell::new(ItemReplies {
                            invocation: Some(invocation),
                            remaining: groups.len(),
                            failure: None,
                            timeout: None,
                        }));
                        let timeout = glib::timeout_add_local_once(REVEAL_TIMEOUT, {
                            let replies = replies.clone();
                            move || {
                                let invocation = {
                                    let mut replies = replies.borrow_mut();
                                    replies.timeout.take();
                                    replies.invocation.take()
                                };
                                if let Some(invocation) = invocation {
                                    invocation.return_dbus_error(
                                        "org.freedesktop.DBus.Error.TimedOut",
                                        "The requested items could not all be revealed in time",
                                    );
                                }
                            }
                        });
                        replies.borrow_mut().timeout = Some(timeout);
                        // All URI, parent, detach and capacity checks above
                        // finish before any group changes a browser window.
                        for (group, target) in groups.into_iter().zip(targets) {
                            let replies = replies.clone();
                            let request = crate::RevealRequest {
                                names: group.names,
                                indexed: None,
                                complete: Some(Box::new(move |result| {
                                    complete_item_group(&replies, result)
                                })),
                                expires: Some(expires),
                                expected_selection: None,
                            };
                            if let Some(target) = target {
                                target.submit(request, &startup);
                            } else {
                                crate::open_window_with_reveal(
                                    &app,
                                    &group.parent,
                                    &home,
                                    &special,
                                    &copy_buffer,
                                    Some(request),
                                );
                            }
                        }
                        present_new_windows(&app, &previous_windows, &startup);
                        return;
                    }
                    if paths.iter().any(|path| device_release::is_preparing(path)) {
                        invocation.return_dbus_error(
                            "org.freedesktop.DBus.Error.Failed",
                            "A requested folder is on a device being detached",
                        );
                        return;
                    }
                    let targets: Vec<_> = paths
                        .iter()
                        .map(|path| reveal_windows::find(&app, path))
                        .collect();
                    let new_count = targets.iter().filter(|target| target.is_none()).count();
                    if crate::browser_window_count(&app) + new_count > crate::WINDOW_LIMIT {
                        invocation.return_dbus_error(
                            "org.freedesktop.DBus.Error.LimitsExceeded",
                            "Too many file windows",
                        );
                        return;
                    }
                    // Validate capacity for the entire call before presenting
                    // or creating any of its requested windows.
                    for (path, target) in paths.into_iter().zip(targets) {
                        if let Some(target) = target {
                            target.present(&startup);
                        } else {
                            crate::open_window(&app, &path, &home, &special, &copy_buffer);
                        }
                    }
                    present_new_windows(&app, &previous_windows, &startup);
                    invocation.return_value(Some(&().to_variant()));
                })
                .build();
            match registration {
                Ok(object) => {
                    activation.object.replace(Some((connection, object)));
                }
                Err(error) => {
                    eprintln!("FileManager1 object unavailable: {error}");
                    activation.stop();
                }
            }
        }
    };
    let name_acquired = {
        let binding = Rc::downgrade(&binding);
        move |_: gio::DBusConnection, _: &str| {
            if let Some(binding) = binding.upgrade().filter(|binding| !binding.stopped.get()) {
                binding.owns.set(binding.object.borrow().is_some());
                if !binding.owns.get() {
                    binding.stop();
                }
            }
        }
    };
    let name_lost = {
        let binding = Rc::downgrade(&binding);
        move |connection: Option<gio::DBusConnection>, _: &str| {
            if let Some(binding) = binding.upgrade().filter(|binding| !binding.stopped.get()) {
                binding.owns.set(false);
                if queued && connection.is_some() {
                    eprintln!("JWM Files is waiting for the current FileManager1 owner to exit");
                } else {
                    binding.stop();
                    eprintln!(
                        "FileManager1 not started: session name unavailable; existing owner unchanged"
                    );
                }
            }
        }
    };
    let claim = move |binding: &Binding| {
        if binding.stopped.get() {
            return;
        }
        let owner = gio::bus_own_name(
            gio::BusType::Session,
            NAME,
            if queued {
                gio::BusNameOwnerFlags::NONE
            } else {
                gio::BusNameOwnerFlags::DO_NOT_QUEUE
            },
            bus_acquired.clone(),
            name_acquired.clone(),
            name_lost.clone(),
        );
        binding.owner.replace(Some(owner));
    };
    if let Some(session) = session {
        // A running or queued broker survives a same-PID JWM restart. The
        // separate guard prevents a second broker joining the public queue.
        let (acquired, lost) = (Rc::downgrade(&binding), Rc::downgrade(&binding));
        let owner = gio::bus_own_name(
            gio::BusType::Session,
            SESSION_NAME,
            gio::BusNameOwnerFlags::DO_NOT_QUEUE,
            |_, _| {},
            move |_, _| {
                if let Some(binding) = acquired.upgrade().filter(|binding| !binding.stopped.get()) {
                    claim(&binding);
                }
            },
            move |_, _| {
                if let Some(binding) = lost.upgrade() {
                    binding.stop();
                }
            },
        );
        binding.control_owner.replace(Some(owner));
        let current = Rc::downgrade(&binding);
        let watch = glib::timeout_add_local(Duration::from_secs(1), move || {
            if let Some(binding) = current.upgrade() {
                if !binding.stopped.get() && session.alive() {
                    return glib::ControlFlow::Continue;
                }
                // The current callback will return Break and remove itself.
                // External stop/drop removes a still-pending watch instead.
                binding.watch.take();
                binding.stop();
            }
            glib::ControlFlow::Break
        });
        binding.watch.replace(Some(watch));
    } else {
        claim(&binding);
    }
    binding
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::ffi::OsStrExt;

    #[test]
    fn forwarded_session_identity_requires_the_same_live_process_start() {
        let pid = std::process::id();
        let session = JwmSession::from_pid(pid).expect("current process is live and owned");
        let identity = session.wire_identity();
        assert_eq!(identity.0, pid);
        assert!(JwmSession::from_wire(identity.0, identity.1).as_ref() == Some(&session));
        assert!(JwmSession::from_wire(identity.0, identity.1.wrapping_add(1)).is_none());
        assert!(JwmSession::from_wire(0, identity.1).is_none());
        assert!(JwmSession::from_wire(1, identity.1).is_none());
        let mut child = std::process::Command::new("sleep")
            .arg("10")
            .spawn()
            .unwrap();
        let original = JwmSession::from_pid(child.id()).expect("new process is live and owned");
        child.kill().unwrap();
        child.wait().unwrap();
        assert!(!original.alive());
        let (pid, started) = original.wire_identity();
        assert!(JwmSession::from_wire(pid, started).is_none());
    }

    #[test]
    fn serialised_folder_arguments_are_bounded_before_path_decoding() {
        assert!(request_paths(&(vec!["file:///a"], "").to_variant(), crate::WINDOW_LIMIT).is_ok());
        assert!(
            request_paths(
                &(vec!["file:///a"], "x".repeat(MAX_STARTUP_BYTES + 1)).to_variant(),
                crate::WINDOW_LIMIT
            )
            .is_err()
        );
        assert!(
            request_paths(
                &(
                    vec!["file:///a"],
                    "x".repeat((BUS_URI_LIMIT + 16) * crate::WINDOW_LIMIT + MAX_STARTUP_BYTES + 33)
                )
                    .to_variant(),
                crate::WINDOW_LIMIT
            )
            .is_err()
        );
        assert!(request_paths(&(vec!["file:///a"],).to_variant(), crate::WINDOW_LIMIT).is_err());
        assert!(
            request_paths(
                &(vec!["file:///a"], "bad\nstartup").to_variant(),
                crate::WINDOW_LIMIT
            )
            .is_err()
        );
        assert_eq!(
            request_paths(
                &(vec!["file:///a"], "token_TIME123").to_variant(),
                crate::WINDOW_LIMIT
            )
            .unwrap()
            .1,
            "token_TIME123"
        );
    }

    #[test]
    fn folder_bus_accepts_exact_native_paths_and_rejects_partial_batches() {
        let paths = native_folders(
            &[
                "file:///tmp/space%20name%25%80".into(),
                "file://localhost/tmp/space%20name%25%80".into(),
                "file:///tmp/second%23name".into(),
            ],
            crate::WINDOW_LIMIT,
        )
        .unwrap();
        assert_eq!(paths[0].as_os_str().as_bytes(), b"/tmp/space name%\x80");
        assert_eq!(paths[1].as_os_str().as_bytes(), b"/tmp/second#name");
        assert_eq!(paths.len(), 2);
        for uri in [
            "file://remote/tmp/a",
            "smb://example/tmp/a",
            "file:///a?b",
            "file:///a#b",
            "file:///a/%00",
            "file:///a/../b",
        ] {
            assert!(
                native_folders(&["file:///good".into(), uri.into()], crate::WINDOW_LIMIT).is_err(),
                "{uri}"
            );
        }
        assert!(native_folders(&[], crate::WINDOW_LIMIT).is_err());
        assert!(
            native_folders(
                &vec!["file:///".into(); crate::WINDOW_LIMIT + 1],
                crate::WINDOW_LIMIT
            )
            .is_err()
        );
    }

    #[test]
    fn item_groups_preserve_parent_order_exact_native_names_and_method_bounds() {
        let values: Vec<String> = vec![
            "file:///second/hidden%80".into(),
            "file:///first/a".into(),
            "file:///second/hidden%EF%BF%BD".into(),
            "file://localhost/second/hidden%80".into(),
        ];
        let (paths, _) = request_paths(
            &(values, "startup_TIME123").to_variant(),
            jwm_file_core::COPY_BATCH_LIMIT,
        )
        .unwrap();
        let groups = group_items(paths).unwrap();
        assert_eq!(groups.len(), 2);
        assert_eq!(groups[0].parent, PathBuf::from("/second"));
        assert_eq!(groups[1].parent, PathBuf::from("/first"));
        assert_eq!(groups[0].names[0].as_bytes(), b"hidden\x80");
        assert_eq!(groups[0].names[1].as_bytes(), b"hidden\xef\xbf\xbd");
        assert_eq!(groups[1].names, [OsString::from("a")]);

        let many = (0..jwm_file_core::COPY_BATCH_LIMIT)
            .map(|index| format!("file:///one/item-{index}"))
            .collect::<Vec<_>>();
        let parameters = (many.clone(), "").to_variant();
        assert!(request_paths(&parameters, crate::WINDOW_LIMIT).is_err());
        let (paths, _) = request_paths(&parameters, jwm_file_core::COPY_BATCH_LIMIT).unwrap();
        assert_eq!(
            group_items(paths).unwrap()[0].names.len(),
            jwm_file_core::COPY_BATCH_LIMIT
        );
        let mut too_many = many;
        too_many.push("file:///one/extra".into());
        assert!(
            request_paths(
                &(too_many, "").to_variant(),
                jwm_file_core::COPY_BATCH_LIMIT
            )
            .is_err()
        );
        assert!(group_items(vec![PathBuf::from("/good/item"), PathBuf::from("/")]).is_err());
        assert!(
            group_items(
                (0..=crate::WINDOW_LIMIT)
                    .map(|index| PathBuf::from(format!("/parent-{index}/item")))
                    .collect()
            )
            .is_err()
        );
    }
}

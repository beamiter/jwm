//! Lazy GIO locations and explicit asynchronous device operations.
use gtk::prelude::*;
use gtk4 as gtk;
use gtk4::{gio, glib};
use std::{
    cell::{Cell, RefCell},
    collections::BTreeMap,
    path::{Path, PathBuf},
    rc::Rc,
};

const MAX_VISIBLE: usize = 64;

#[derive(Debug, Eq, PartialEq)]
struct MountedPlace {
    name: String,
    path: PathBuf,
}

fn native_path(path: Option<PathBuf>) -> Option<PathBuf> {
    path.filter(|path| path.is_absolute() && path != Path::new("/"))
}

fn display_name(label: &str, fallback: &Path) -> String {
    if label.trim().is_empty() {
        jwm_file_core::display_native_name(fallback.file_name().unwrap_or(fallback.as_os_str()))
    } else {
        label.escape_debug().to_string()
    }
}

fn native_places(
    mounts: impl IntoIterator<Item = (String, Option<PathBuf>, bool)>,
) -> Vec<MountedPlace> {
    let mut named = BTreeMap::new();
    for (label, path, shadowed) in mounts {
        if let Some(path) = native_path(path)
            && !shadowed
        {
            let label = display_name(&label, &path);
            let name = named.entry(path).or_insert_with(|| label.clone());
            if label < *name {
                *name = label;
            }
        }
    }
    let mut results: Vec<_> = named
        .into_iter()
        .map(|(path, name)| MountedPlace { name, path })
        .collect();
    results.sort_by(|a, b| a.name.cmp(&b.name).then(a.path.cmp(&b.path)));
    results
}

fn local_volume(device: Option<&str>, activation_uri: Option<&str>) -> bool {
    if let Some(uri) = activation_uri {
        return native_path(crate::native_path::local_file_uri(uri, 16 * 1024).ok()).is_some();
    }
    device.is_some_and(|device| {
        let device = Path::new(device);
        device.is_absolute() && device.starts_with("/dev") && device != Path::new("/dev")
    })
}

fn mount_path(mount: &gio::Mount) -> Option<PathBuf> {
    (!mount.is_shadowed())
        .then(|| native_path(mount.root().path()))
        .flatten()
}

fn volume_is_local(volume: &gio::Volume) -> bool {
    local_volume(
        volume.identifier("unix-device").as_deref(),
        volume.activation_root().map(|file| file.uri()).as_deref(),
    )
}

#[derive(Clone)]
enum DeviceAction {
    Mount(gio::Volume),
    Unmount(gio::Mount),
    EjectMount(gio::Mount),
    EjectVolume(gio::Volume),
}

impl DeviceAction {
    fn detach_root(&self) -> Option<PathBuf> {
        match self {
            Self::Unmount(mount) | Self::EjectMount(mount) => mount_path(mount),
            Self::Mount(_) | Self::EjectVolume(_) => None,
        }
    }

    fn verb(&self) -> &'static str {
        match self {
            Self::Mount(_) => "挂载",
            Self::Unmount(_) => "卸载",
            Self::EjectMount(_) | Self::EjectVolume(_) => "弹出",
        }
    }

    fn available(&self, monitor: &gio::VolumeMonitor) -> bool {
        match self {
            Self::Mount(volume) => {
                monitor.volumes().contains(volume)
                    && volume_is_local(volume)
                    && volume.get_mount().is_none()
                    && volume.can_mount()
            }
            Self::EjectVolume(volume) => {
                monitor.volumes().contains(volume)
                    && volume_is_local(volume)
                    && volume.get_mount().is_none()
                    && volume.can_eject()
            }
            Self::Unmount(mount) => {
                monitor.mounts().contains(mount)
                    && mount_path(mount).is_some()
                    && mount.can_unmount()
            }
            Self::EjectMount(mount) => {
                monitor.mounts().contains(mount) && mount_path(mount).is_some() && mount.can_eject()
            }
        }
    }
}

struct Subscription {
    monitor: gio::VolumeMonitor,
    handlers: Vec<glib::SignalHandlerId>,
}

impl Drop for Subscription {
    fn drop(&mut self) {
        for handler in self.handlers.drain(..) {
            self.monitor.disconnect(handler);
        }
    }
}

#[derive(Default)]
struct OperationState {
    generation: Cell<u64>,
    active: RefCell<Option<gio::Cancellable>>,
}

impl OperationState {
    fn begin(&self) -> Option<(u64, gio::Cancellable)> {
        if self.active.borrow().is_some() {
            return None;
        }
        let generation = self.generation.get().wrapping_add(1);
        self.generation.set(generation);
        let cancel = gio::Cancellable::new();
        self.active.replace(Some(cancel.clone()));
        Some((generation, cancel))
    }

    fn finish(&self, generation: u64) -> Option<bool> {
        if self.generation.get() != generation {
            return None;
        }
        self.active.take().map(|cancel| cancel.is_cancelled())
    }

    fn current(&self, generation: u64) -> bool {
        self.generation.get() == generation
            && self
                .active
                .borrow()
                .as_ref()
                .is_some_and(|cancel| !cancel.is_cancelled())
    }

    fn cancel(&self) {
        self.generation.set(self.generation.get().wrapping_add(1));
        if let Some(cancel) = self.active.take() {
            cancel.cancel();
        }
    }
}

struct Devices {
    expander: glib::WeakRef<gtk::Expander>,
    list: glib::WeakRef<gtk::Box>,
    status: glib::WeakRef<gtk::Label>,
    cancel: glib::WeakRef<gtk::Button>,
    subscription: RefCell<Option<Subscription>>,
    operation: OperationState,
    open: Rc<dyn Fn(PathBuf)>,
}

impl Devices {
    fn notice(&self, message: &str) {
        if let Some(status) = self.status.upgrade() {
            status.set_text(message);
            status.set_visible(!message.is_empty());
        }
    }

    fn monitor(&self) -> Option<gio::VolumeMonitor> {
        self.subscription
            .borrow()
            .as_ref()
            .map(|s| s.monitor.clone())
    }

    fn button(self: &Rc<Self>, title: &str, action: DeviceAction) -> gtk::Button {
        let button = gtk::Button::with_label(title);
        let devices = Rc::downgrade(self);
        button.connect_clicked(move |_| {
            if let Some(devices) = devices.upgrade() {
                devices.start(action.clone());
            }
        });
        button
    }

    fn refresh(self: &Rc<Self>) {
        let (Some(list), Some(monitor)) = (self.list.upgrade(), self.monitor()) else {
            return;
        };
        while let Some(widget) = list.first_child() {
            list.remove(&widget);
        }
        let mounts = monitor.mounts();
        let places = native_places(mounts.iter().map(|mount| {
            (
                mount.name().to_string(),
                mount.root().path(),
                mount.is_shadowed(),
            )
        }));
        let mut count = places.len();
        for MountedPlace { name, path } in places.into_iter().take(MAX_VISIBLE) {
            let row = gtk::Box::new(gtk::Orientation::Horizontal, 2);
            let label = gtk::Label::new(Some(&name));
            label.set_xalign(0.0);
            label.set_ellipsize(gtk::pango::EllipsizeMode::Middle);
            let open = gtk::Button::new();
            open.set_hexpand(true);
            open.set_child(Some(&label));
            open.set_tooltip_text(Some(&jwm_file_core::display_native_name(path.as_os_str())));
            let mount = mounts
                .iter()
                .find(|mount| mount_path(mount).as_ref() == Some(&path))
                .cloned();
            let devices = Rc::downgrade(self);
            let selected_mount = mount.clone();
            open.connect_clicked(move |_| {
                if let Some(devices) = devices.upgrade()
                    && let Some(monitor) = devices.monitor()
                    && let Some(mount) = &selected_mount
                {
                    if monitor.mounts().contains(mount) && mount_path(mount).as_ref() == Some(&path)
                    {
                        (devices.open)(path.clone());
                    } else {
                        devices.notice("设备位置已变化，请重新选择。");
                        devices.refresh();
                    }
                }
            });
            row.append(&open);
            if let Some(mount) = mount {
                if mount.can_unmount() {
                    row.append(&self.button("卸载", DeviceAction::Unmount(mount.clone())));
                }
                if mount.can_eject() {
                    row.append(&self.button("弹出", DeviceAction::EjectMount(mount)));
                }
            }
            list.append(&row);
        }
        let mut volumes: Vec<_> = monitor
            .volumes()
            .into_iter()
            .filter(|volume| {
                volume.get_mount().is_none()
                    && volume_is_local(volume)
                    && (volume.can_mount() || volume.can_eject())
            })
            .collect();
        volumes.sort_by_cached_key(|volume| {
            (volume.name().to_string(), volume.identifier("unix-device"))
        });
        let remaining = MAX_VISIBLE.saturating_sub(count);
        count += volumes.len();
        for volume in volumes.into_iter().take(remaining) {
            let row = gtk::Box::new(gtk::Orientation::Horizontal, 2);
            let label = gtk::Label::new(Some(&volume.name().escape_debug().to_string()));
            label.set_xalign(0.0);
            label.set_hexpand(true);
            label.set_ellipsize(gtk::pango::EllipsizeMode::Middle);
            label.set_tooltip_text(volume.identifier("unix-device").as_deref());
            row.append(&label);
            if volume.can_mount() {
                row.append(&self.button("挂载并打开", DeviceAction::Mount(volume.clone())));
            }
            if volume.can_eject() {
                row.append(&self.button("弹出", DeviceAction::EjectVolume(volume)));
            }
            list.append(&row);
        }
        if count == 0 {
            let empty = gtk::Label::new(Some("没有可用的本地设备"));
            empty.set_wrap(true);
            empty.set_xalign(0.0);
            list.append(&empty);
        } else if count > MAX_VISIBLE {
            let more = gtk::Label::new(Some(&format!("另有 {} 个位置未列出", count - MAX_VISIBLE)));
            more.set_wrap(true);
            list.append(&more);
        }
        list.set_sensitive(self.operation.active.borrow().is_none());
        if let Some(cancel) = self.cancel.upgrade() {
            cancel.set_visible(self.operation.active.borrow().is_some());
        }
    }

    fn start(self: &Rc<Self>, action: DeviceAction) {
        let Some(monitor) = self.monitor() else {
            return;
        };
        if !action.available(&monitor) {
            self.notice("设备已断开或状态已变化，请重新选择。");
            self.refresh();
            return;
        }
        let Some((generation, cancel)) = self.operation.begin() else {
            return;
        };
        self.notice(&format!("正在{}设备…", action.verb()));
        self.refresh();
        if let Some(root) = action.detach_root() {
            self.notice("正在释放此设备的打开位置…");
            let devices = Rc::downgrade(self);
            glib::MainContext::default().spawn_local(async move {
                let prepared = crate::device_release::prepare(root.clone(), cancel.clone()).await;
                let Some(devices) = devices.upgrade() else {
                    return;
                };
                if !devices.operation.current(generation) {
                    if devices.operation.finish(generation).is_some() && devices.monitor().is_some()
                    {
                        devices.notice("已取消设备操作。");
                        devices.refresh();
                    }
                    return;
                }
                let lease = match prepared {
                    Ok(lease) => lease,
                    Err(error) => {
                        devices.operation.finish(generation);
                        devices.notice(&format!("无法{}设备：{error}", action.verb()));
                        devices.refresh();
                        return;
                    }
                };
                if !devices
                    .monitor()
                    .is_some_and(|monitor| action.available(&monitor))
                    || action.detach_root().as_ref() != Some(&root)
                {
                    devices.operation.finish(generation);
                    devices.notice("设备已断开或状态已变化，请重新选择。");
                    devices.refresh();
                    return;
                }
                devices.start_gio(generation, cancel, action, Some(lease));
            });
            return;
        }
        self.start_gio(generation, cancel, action, None);
    }

    fn start_gio(
        self: &Rc<Self>,
        generation: u64,
        cancel: gio::Cancellable,
        action: DeviceAction,
        lease: Option<crate::device_release::Lease>,
    ) {
        self.notice(&format!("正在{}设备…", action.verb()));
        let parent = self
            .expander
            .upgrade()
            .and_then(|expander| expander.root())
            .and_downcast::<gtk::Window>();
        let mount_operation = gtk::MountOperation::new(parent.as_ref());
        let operation = mount_operation.clone();
        let devices = Rc::downgrade(self);
        let selected = action.clone();
        let complete = move |result| {
            let _operation = operation;
            let _lease = lease;
            if let Some(devices) = devices.upgrade() {
                devices.complete(generation, selected, result);
            }
        };
        // GIO keeps the mount operation alive while authentication or busy-file
        // decisions are pending. Its parent is the current browser window.
        match action {
            DeviceAction::Mount(volume) => volume.mount(
                gio::MountMountFlags::NONE,
                Some(&mount_operation),
                Some(&cancel),
                complete,
            ),
            DeviceAction::Unmount(mount) => mount.unmount_with_operation(
                gio::MountUnmountFlags::NONE,
                Some(&mount_operation),
                Some(&cancel),
                complete,
            ),
            DeviceAction::EjectMount(mount) => mount.eject_with_operation(
                gio::MountUnmountFlags::NONE,
                Some(&mount_operation),
                Some(&cancel),
                complete,
            ),
            DeviceAction::EjectVolume(volume) => volume.eject_with_operation(
                gio::MountUnmountFlags::NONE,
                Some(&mount_operation),
                Some(&cancel),
                complete,
            ),
        }
    }

    fn complete(
        self: &Rc<Self>,
        generation: u64,
        action: DeviceAction,
        result: Result<(), glib::Error>,
    ) {
        let Some(cancelled) = self.operation.finish(generation) else {
            return;
        };
        if self.monitor().is_none() {
            return;
        }
        if cancelled {
            self.notice("设备操作已结束，请重新选择位置。");
            self.refresh();
            return;
        }
        match result {
            Err(error) => self.notice(&format!("{}失败：{error}", action.verb())),
            Ok(()) => {
                self.notice(&format!("设备已{}。", action.verb()));
                if let DeviceAction::Mount(volume) = action {
                    let path = self
                        .monitor()
                        .and_then(|monitor| {
                            monitor
                                .volumes()
                                .contains(&volume)
                                .then(|| {
                                    volume
                                        .get_mount()
                                        .filter(|mount| monitor.mounts().contains(mount))
                                })
                                .flatten()
                        })
                        .and_then(|mount| mount_path(&mount));
                    if let Some(path) = path {
                        (self.open)(path);
                    } else {
                        self.notice("挂载已结束，设备未提供可打开的本地位置。");
                    }
                }
            }
        }
        self.refresh();
    }

    fn expand(self: &Rc<Self>) {
        if self.monitor().is_some() {
            return;
        }
        let monitor = gio::VolumeMonitor::get();
        let mount_changed = {
            let devices = Rc::downgrade(self);
            move |_: &gio::VolumeMonitor, _: &gio::Mount| {
                if let Some(devices) = devices.upgrade() {
                    devices.refresh();
                }
            }
        };
        let volume_changed = {
            let devices = Rc::downgrade(self);
            move |_: &gio::VolumeMonitor, _: &gio::Volume| {
                if let Some(devices) = devices.upgrade() {
                    devices.refresh();
                }
            }
        };
        let handlers = vec![
            monitor.connect_mount_added(mount_changed.clone()),
            monitor.connect_mount_changed(mount_changed.clone()),
            monitor.connect_mount_removed(mount_changed),
            monitor.connect_volume_added(volume_changed.clone()),
            monitor.connect_volume_changed(volume_changed.clone()),
            monitor.connect_volume_removed(volume_changed),
        ];
        self.subscription
            .replace(Some(Subscription { monitor, handlers }));
        self.refresh();
    }

    fn stop(&self) {
        if self.operation.active.borrow().is_some() {
            self.notice("已请求取消设备操作。");
        }
        self.operation.cancel();
        self.subscription.take();
    }
}

pub(super) fn install(open: impl Fn(PathBuf) + 'static) -> gtk::Expander {
    let expander = gtk::Expander::new(Some("设备"));
    expander.set_tooltip_text(Some("打开本地设备，或主动挂载、卸载和弹出"));
    let column = gtk::Box::new(gtk::Orientation::Vertical, 4);
    let list = gtk::Box::new(gtk::Orientation::Vertical, 2);
    list.set_widget_name("jwm-files-mounted-list");
    let scroll = gtk::ScrolledWindow::builder()
        .min_content_height(72)
        .max_content_height(180)
        .propagate_natural_height(true)
        .child(&list)
        .build();
    column.append(&scroll);
    let status = gtk::Label::new(None);
    status.set_wrap(true);
    status.set_xalign(0.0);
    status.set_visible(false);
    status.set_widget_name("jwm-files-device-status");
    column.append(&status);
    let cancel = gtk::Button::with_label("取消设备操作");
    cancel.set_visible(false);
    column.append(&cancel);
    expander.set_child(Some(&column));
    let devices = Rc::new(Devices {
        expander: expander.downgrade(),
        list: list.downgrade(),
        status: status.downgrade(),
        cancel: cancel.downgrade(),
        subscription: RefCell::new(None),
        operation: OperationState::default(),
        open: Rc::new(open),
    });
    cancel.connect_clicked({
        let devices = devices.clone();
        move |_| {
            if let Some(cancel) = devices.operation.active.borrow().as_ref() {
                cancel.cancel();
                devices.notice("正在取消设备操作…");
            }
        }
    });
    expander.connect_expanded_notify({
        let devices = devices.clone();
        move |expander| {
            if expander.is_expanded() {
                devices.expand();
            } else {
                devices.stop();
            }
        }
    });
    expander.connect_destroy(move |_| devices.stop());
    expander
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{ffi::OsString, os::unix::ffi::OsStringExt};

    #[test]
    fn uses_native_mount_paths_and_excludes_remote_shadowed_root_and_duplicates() {
        let raw = PathBuf::from(OsString::from_vec(b"/media/photos %\x80".to_vec()));
        let places = native_places([
            ("old label".into(), Some(raw.clone()), false),
            ("Camera".into(), Some(raw.clone()), false),
            (
                "Same text".into(),
                Some(PathBuf::from("/media/other")),
                false,
            ),
            ("remote URI".into(), None, false),
            ("relative".into(), Some(PathBuf::from("mount")), false),
            (
                "shadowed".into(),
                Some(PathBuf::from("/media/shadow")),
                true,
            ),
            ("root".into(), Some(PathBuf::from("/")), false),
        ]);
        assert_eq!(
            places,
            [
                MountedPlace {
                    name: "Camera".into(),
                    path: raw
                },
                MountedPlace {
                    name: "Same text".into(),
                    path: "/media/other".into()
                }
            ]
        );
    }

    #[test]
    fn mountable_locations_require_native_device_or_local_activation_root() {
        assert!(local_volume(Some("/dev/sdb1"), None));
        assert!(local_volume(None, Some("file:///media/volume%20name")));
        assert!(!local_volume(Some("/dev/sdb1"), Some("smb://server/share")));
        assert!(!local_volume(
            Some("/dev/sdb1"),
            Some("file://remote/media/volume")
        ));
        assert!(!local_volume(None, Some("file:///")));
        assert!(!local_volume(Some("relative"), None));
        assert!(!local_volume(None, None));
    }

    #[test]
    fn stopped_or_replaced_operations_cannot_navigate_a_reopened_panel() {
        let state = OperationState::default();
        let (first, cancel) = state.begin().unwrap();
        assert!(state.current(first));
        assert!(state.begin().is_none());
        state.cancel();
        assert!(cancel.is_cancelled());
        let (next, _) = state.begin().unwrap();
        assert!(!state.current(first));
        assert!(state.current(next));
        assert_eq!(state.finish(first), None);
        assert!(state.active.borrow().is_some());
        assert_eq!(state.finish(next), Some(false));
        assert_eq!(state.finish(next), None);
        let (third, cancel) = state.begin().unwrap();
        cancel.cancel();
        assert!(!state.current(third));
        assert_eq!(state.finish(third), Some(true));
    }

    #[test]
    #[ignore = "requires a private graphical display; run separately from other GTK tests"]
    fn native_devices_panel_reopen_does_not_open_a_location() {
        gtk::init().unwrap();
        let opened = Rc::new(Cell::new(0));
        let expander = install({
            let opened = opened.clone();
            move |_| opened.set(opened.get() + 1)
        });
        let window = gtk::Window::new();
        window.set_child(Some(&expander));
        window.present();
        let context = glib::MainContext::default();
        for _ in 0..20 {
            expander.set_expanded(true);
            for _ in 0..16 {
                if !context.iteration(false) {
                    break;
                }
            }
            expander.set_expanded(false);
        }
        assert_eq!(opened.get(), 0);
        window.destroy();
    }
}

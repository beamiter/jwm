//! Read-only metadata for native items. Never follows the last symlink.
use crate::{
    browser_chrome, checksum_ui, copy_operations, device_release, directory_usage_ui, native_path,
    permissions_ui,
    remote_location::{RemoteEntry, RemoteEntryKind, RemoteLocation},
    remote_workspace::Workspace,
    row_model::FileRowModel,
    selection::{self, PrimarySelectionExt},
};
use gtk::prelude::*;
use gtk4 as gtk;
use gtk4::{gio, glib};
use jwm_file_core::{FileEntry, FileIdentity, Location};
use std::{
    cell::RefCell,
    path::{Path, PathBuf},
    rc::Rc,
    sync::{Arc, Weak},
    time::Duration,
};

const TITLE: &str = "JWM Files · Properties";
const MAX_PANELS: usize = 4;
const NO_ROOM: &str = "最多同时打开四个属性窗口。";
const CHANGED: &str = "选中的项目已改变，请重新选择。";
const ATTRS: &str = "standard::type,standard::size,standard::symlink-target,time::modified,unix::device,unix::inode,unix::mode,unix::uid,unix::gid";

pub(super) fn identity_matches(info: &gio::FileInfo, expected: FileIdentity) -> bool {
    native_identity(info) == Some(expected)
}

fn native_identity(info: &gio::FileInfo) -> Option<FileIdentity> {
    (info.has_attribute("unix::device") && info.has_attribute("unix::inode")).then(|| {
        FileIdentity {
            device: u64::from(info.attribute_uint32("unix::device")),
            inode: info.attribute_uint64("unix::inode"),
        }
    })
}

pub(super) fn format_symbolic_mode(mode: u32) -> String {
    let mut text = String::with_capacity(9);
    for (shift, special, upper, lower) in [
        (6, 0o4000u32, 'S', 's'),
        (3, 0o2000u32, 'S', 's'),
        (0, 0o1000u32, 'T', 't'),
    ] {
        let bits = (mode >> shift) & 0o7;
        text.push(if bits & 0o4 != 0 { 'r' } else { '-' });
        text.push(if bits & 0o2 != 0 { 'w' } else { '-' });
        text.push(match (bits & 0o1 != 0, mode & special != 0) {
            (true, true) => lower,
            (false, true) => upper,
            (true, false) => 'x',
            (false, false) => '-',
        });
    }
    text
}

fn render(info: &gio::FileInfo) -> String {
    let kind = match info.file_type() {
        gio::FileType::Directory => "目录",
        gio::FileType::Regular => "普通文件",
        gio::FileType::SymbolicLink => "符号链接",
        _ => "其他",
    };
    let mut text = vec![format!("类型：{kind}")];
    if info.file_type() == gio::FileType::Regular && info.has_attribute("standard::size") {
        let size = info.size();
        text.push(u64::try_from(size).map_or_else(|_| format!("大小：{size} 字节"), size_text));
    }
    if info.has_attribute("standard::symlink-target")
        && let Some(target) = info.symlink_target()
    {
        text.push(format!(
            "链接指向：{}",
            crate::trash_ui::display_path(target.as_os_str())
        ));
    }
    if let Some(time) = info
        .modification_date_time()
        .and_then(|time| time.format("%Y-%m-%d %H:%M:%S %Z").ok())
    {
        text.push(format!("修改时间：{time}"));
    }
    if info.has_attribute("unix::mode") {
        let mode = info.attribute_uint32("unix::mode") & 0o7777;
        text.push(format!(
            "权限：{mode:04o}（{}）",
            format_symbolic_mode(mode)
        ));
    }
    if info.has_attribute("unix::uid") && info.has_attribute("unix::gid") {
        text.push(format!(
            "所有者：{}:{}",
            info.attribute_uint32("unix::uid"),
            info.attribute_uint32("unix::gid")
        ));
    }
    text.join("\n")
}

fn size_text(bytes: u64) -> String {
    if bytes >= 1024 {
        let human = glib::format_size_full(bytes, glib::FormatSizeFlags::IEC_UNITS);
        format!("大小：{bytes} 字节（{human}）")
    } else {
        format!("大小：{bytes} 字节")
    }
}

pub(super) fn has_room(app: &gtk::Application, new_panels: usize) -> bool {
    app.windows()
        .iter()
        .filter(|window| window.title().as_deref() == Some(TITLE))
        .count()
        .checked_add(new_panels)
        .is_some_and(|count| count <= MAX_PANELS)
}

pub(super) async fn read_properties(
    paths: Vec<PathBuf>,
) -> Result<Vec<(PathBuf, gio::FileInfo)>, (PathBuf, glib::Error)> {
    if paths.is_empty()
        || paths.len() > crate::WINDOW_LIMIT
        || paths.iter().any(|path| !path.is_absolute())
    {
        return Err((
            paths
                .iter()
                .find(|path| !path.is_absolute())
                .or(paths.first())
                .cloned()
                .unwrap_or_default(),
            glib::Error::new(
                gio::IOErrorEnum::InvalidArgument,
                "Expected a bounded nonempty list of absolute native paths",
            ),
        ));
    }
    let mut items = Vec::with_capacity(paths.len());
    for path in paths {
        let info = gio::File::for_path(&path)
            .query_info_future(
                ATTRS,
                gio::FileQueryInfoFlags::NOFOLLOW_SYMLINKS,
                glib::Priority::DEFAULT,
            )
            .await
            .map_err(|error| (path.clone(), error))?;
        items.push((path, info));
    }
    Ok(items)
}

fn panel(app: &gtk::Application, parent: Option<&gtk::Window>) -> (gtk::Window, gtk::Box) {
    let panel = gtk::Window::builder()
        .application(app)
        .title(TITLE)
        .default_width(580)
        .default_height(300)
        .build();
    browser_chrome::style(&panel);
    panel.add_css_class("jwm-properties-window");
    if let Some(parent) = parent {
        panel.set_transient_for(Some(parent));
        panel.set_destroy_with_parent(true);
    }
    let layout = gtk::Box::new(gtk::Orientation::Vertical, 12);
    (panel, layout)
}

fn append_item(
    panel: &gtk::Window,
    layout: &gtk::Box,
    path: &Path,
    grouped: bool,
    operations: Arc<copy_operations::Client>,
) -> (
    gtk::Label,
    std::rc::Rc<directory_usage_ui::Section>,
    std::rc::Rc<checksum_ui::Section>,
    std::rc::Rc<permissions_ui::Section>,
) {
    let card = gtk::Box::new(gtk::Orientation::Vertical, 8);
    card.add_css_class("jwm-property-card");
    let add_heading = |label| {
        let heading = gtk::Label::new(Some(label));
        heading.set_xalign(0.0);
        heading.add_css_class("heading");
        card.append(&heading);
    };
    if !grouped {
        add_heading("路径");
    }
    card.append(&display_address(
        &crate::trash_ui::display_path(path.as_os_str()),
        native_path::path_text(path).0,
        "复制完整路径",
        grouped,
    ));
    if !grouped {
        add_heading("文件属性");
    }
    let detail = property_details("正在读取属性…");
    card.append(&detail);
    let usage = directory_usage_ui::Section::attach(panel, &card, path);
    let checksum = checksum_ui::Section::attach(panel, &card, path);
    let permissions = permissions_ui::Section::attach(panel, &card, path, &detail, operations);
    layout.append(&card);
    (detail, usage, checksum, permissions)
}

fn display_address(
    display: &str,
    copied_text: String,
    copy_label: &str,
    heading: bool,
) -> gtk::Box {
    let row = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    let name = gtk::Label::new(Some(display));
    name.set_widget_name("jwm-files-property-path");
    name.set_xalign(0.0);
    name.set_hexpand(true);
    name.set_wrap(true);
    name.set_wrap_mode(gtk::pango::WrapMode::WordChar);
    name.set_selectable(true);
    if heading {
        name.add_css_class("heading");
    }
    row.append(&name);
    let copy_path = gtk::Button::from_icon_name("edit-copy-symbolic");
    copy_path.add_css_class("flat");
    copy_path.set_valign(gtk::Align::Start);
    copy_path.set_tooltip_text(Some(copy_label));
    browser_chrome::accessible_text(&copy_path, copy_label, None);
    copy_path.connect_clicked(move |button| {
        gtk::prelude::WidgetExt::display(button)
            .clipboard()
            .set_text(&copied_text);
        button.set_icon_name("object-select-symbolic");
        let weak = button.downgrade();
        glib::timeout_add_local_once(Duration::from_secs(2), move || {
            if let Some(button) = weak.upgrade() {
                button.set_icon_name("edit-copy-symbolic");
            }
        });
    });
    row.append(&copy_path);
    row
}

fn property_details(text: &str) -> gtk::Label {
    let detail = gtk::Label::new(Some(text));
    detail.set_xalign(0.0);
    detail.set_wrap(true);
    detail.set_selectable(true);
    detail.set_widget_name("jwm-files-property-detail");
    detail
}

fn enable_sections(
    info: &gio::FileInfo,
    usage: &directory_usage_ui::Section,
    checksum: &checksum_ui::Section,
    permissions: &permissions_ui::Section,
) {
    if let Some(identity) = native_identity(info) {
        let kind = info.file_type();
        match kind {
            gio::FileType::Directory => usage.enable(identity),
            gio::FileType::Regular => checksum.enable(identity),
            _ => {}
        }
        if matches!(kind, gio::FileType::Regular | gio::FileType::Directory)
            && info.has_attribute("unix::mode")
            && info.has_attribute("unix::uid")
            && info.attribute_uint32("unix::uid") == jwm_file_core::current_effective_uid()
        {
            let mode = info.attribute_uint32("unix::mode") & 0o7777;
            permissions.enable(identity, mode, kind == gio::FileType::Regular);
        }
    }
}

fn finish_panel(panel: &gtk::Window, layout: &gtk::Box) {
    let close = gtk::Button::with_label("关闭");
    close.set_halign(gtk::Align::End);
    close.connect_clicked({
        let panel = panel.downgrade();
        move |_| {
            if let Some(panel) = panel.upgrade() {
                panel.close();
            }
        }
    });
    let close_on_escape = gtk::EventControllerKey::new();
    close_on_escape.connect_key_pressed({
        let panel = panel.downgrade();
        move |_, key, _, _| {
            if key != gtk::gdk::Key::Escape {
                return glib::Propagation::Proceed;
            }
            if let Some(panel) = panel.upgrade() {
                panel.close();
            }
            glib::Propagation::Stop
        }
    });
    panel.add_controller(close_on_escape);
    layout.append(&close);
    layout.set_margin_start(16);
    layout.set_margin_end(16);
    layout.set_margin_top(14);
    layout.set_margin_bottom(14);
    let scroll = gtk::ScrolledWindow::builder().child(layout).build();
    panel.set_child(Some(&scroll));
}

pub(super) fn show_resolved(
    app: &gtk::Application,
    parent: Option<&gtk::Window>,
    items: Vec<(PathBuf, gio::FileInfo)>,
    operations: Arc<copy_operations::Client>,
) -> bool {
    if items.is_empty()
        || items.len() > crate::WINDOW_LIMIT
        || !has_room(app, 1)
        || items.iter().any(|(path, _)| !path.is_absolute())
    {
        return false;
    }
    let (panel, layout) = panel(app, parent);
    let grouped = items.len() > 1;
    if grouped {
        panel.set_default_size(560, 440);
    }
    for (index, (path, info)) in items.into_iter().enumerate() {
        if index != 0 {
            layout.append(&gtk::Separator::new(gtk::Orientation::Horizontal));
        }
        let (detail, usage, checksum, permissions) =
            append_item(&panel, &layout, &path, grouped, operations.clone());
        detail.set_text(&render(&info));
        enable_sections(&info, &usage, &checksum, &permissions);
    }
    finish_panel(&panel, &layout);
    panel.present();
    true
}

pub(super) fn show_remote(
    parent: &gtk::ApplicationWindow,
    location: &RemoteLocation,
    entry: &RemoteEntry,
) -> bool {
    let Some(app) = parent.application().filter(|app| has_room(app, 1)) else {
        return false;
    };
    let (panel, layout) = panel(&app, Some(parent.upcast_ref()));
    let card = gtk::Box::new(gtk::Orientation::Vertical, 8);
    card.add_css_class("jwm-property-card");
    let name = gtk::Label::builder()
        .label(jwm_file_core::display_native_name(&entry.name))
        .xalign(0.0)
        .wrap(true)
        .selectable(true)
        .build();
    name.add_css_class("heading");
    card.append(&name);
    let address = location.uri();
    card.append(&display_address(
        &address,
        address.clone(),
        "复制远程地址",
        false,
    ));
    let kind = match entry.kind {
        RemoteEntryKind::Directory => "目录",
        RemoteEntryKind::File => "普通文件",
        RemoteEntryKind::Symlink => "符号链接",
        RemoteEntryKind::Other => "其他",
    };
    let mut details = format!("类型：{kind}");
    if let Some(bytes) = entry.size {
        details.push('\n');
        details.push_str(&size_text(bytes));
    }
    if let Some(modified) = entry
        .modified
        .and_then(|time| crate::primary_list::format_modified(time, "%Y-%m-%d %H:%M:%S %z"))
    {
        details.push_str(&format!("\n修改时间：{modified}"));
    }
    card.append(&property_details(&details));
    layout.append(&card);
    finish_panel(&panel, &layout);
    panel.present();
    true
}

pub(super) fn show(
    app: &gtk::Application,
    parent: Option<&gtk::Window>,
    path: &Path,
    expected: Option<FileIdentity>,
    operations: Arc<copy_operations::Client>,
) -> bool {
    if !path.is_absolute() || !has_room(app, 1) {
        return false;
    }
    let (panel, layout) = panel(app, parent);
    let (detail, usage, checksum, permissions) =
        append_item(&panel, &layout, path, false, operations);
    finish_panel(&panel, &layout);
    let cancel = gio::Cancellable::new();
    panel.connect_close_request({
        let cancel = cancel.clone();
        move |_| {
            cancel.cancel();
            glib::Propagation::Proceed
        }
    });
    panel.connect_destroy({
        let cancel = cancel.clone();
        move |_| cancel.cancel()
    });
    let detail = detail.downgrade();
    let active = cancel.clone();
    gio::File::for_path(path).query_info_async(
        ATTRS,
        gio::FileQueryInfoFlags::NOFOLLOW_SYMLINKS,
        glib::Priority::DEFAULT,
        Some(&cancel),
        move |result| {
            if active.is_cancelled() {
                return;
            }
            if let Some(detail) = detail.upgrade() {
                let text = match result {
                    Ok(info)
                        if expected.is_none_or(|expected| identity_matches(&info, expected)) =>
                    {
                        enable_sections(&info, &usage, &checksum, &permissions);
                        render(&info)
                    }
                    Ok(_) => CHANGED.to_owned(),
                    Err(error) => format!("无法读取属性：{error}"),
                };
                detail.set_text(&text);
            }
        },
    );
    panel.present();
    true
}

struct GroupScope {
    entries: Weak<Vec<FileEntry>>,
    tab: crate::TabId,
    scan_epoch: u64,
    selected: gtk::Bitset,
}

impl GroupScope {
    fn current(&self, browser: &crate::Browser, selection: &gtk::MultiSelection) -> bool {
        browser.pending.is_none()
            && !browser.in_knowledge()
            && browser.parent.is_some()
            && browser.tabs.active_id() == self.tab
            && browser.comparison_scan_epoch == self.scan_epoch
            && self
                .entries
                .upgrade()
                .is_some_and(|entries| Arc::ptr_eq(&entries, &browser.entries))
            && selection.selection().equals(&self.selected)
            && selection
                .model()
                .and_downcast::<FileRowModel>()
                .is_some_and(|model| model.represents(&browser.entries))
    }
}

fn cancel_read(read: &RefCell<Option<glib::JoinHandle<()>>>) {
    if let Some(task) = read.take() {
        task.abort();
    }
}

pub(super) fn install(
    window: &gtk::ApplicationWindow,
    state: &crate::Shared,
    selection: &gtk::MultiSelection,
    status: &gtk::Label,
    remote: &Rc<Workspace>,
) {
    let action = gio::SimpleAction::new("item-properties", None);
    let read = Rc::new(RefCell::new(None));
    selection.connect_selected_notify({
        let read = read.clone();
        move |_| cancel_read(&read)
    });
    window.connect_destroy({
        let read = read.clone();
        move |_| cancel_read(&read)
    });
    let (weak, state, selection, status) = (
        window.downgrade(),
        state.clone(),
        selection.clone(),
        status.clone(),
    );
    let remote = Rc::downgrade(remote);
    action.connect_activate(move |_, _| {
        let Some(window) = weak.upgrade() else { return };
        let Some(app) = window.application() else {
            return;
        };
        if crate::comparison::has_focus(&window) || state.borrow().in_knowledge() {
            return;
        }
        cancel_read(&read);
        if let Some(remote) = remote.upgrade()
            && remote.location().is_some()
        {
            remote.selected_properties();
            return;
        }
        let selected = selection.selection();
        if selected.is_empty() {
            status.set_text("请选择要查看属性的项目。");
            return;
        }
        if selected.size() > crate::WINDOW_LIMIT as u64 {
            status.set_text(&format!(
                "最多同时查看 {} 个项目的属性。",
                crate::WINDOW_LIMIT
            ));
            return;
        }
        let (scope, items) = {
            let browser = state.borrow();
            if browser.pending.is_some()
                || browser.parent.is_none()
                || !selection
                    .model()
                    .and_downcast::<FileRowModel>()
                    .is_some_and(|model| model.represents(&browser.entries))
            {
                return;
            }
            let items = selection::positions(&selected)
                .map(|position| {
                    let entry = browser.entries.get(position as usize)?;
                    let Location::Local(path) = &entry.location;
                    Some((path.clone(), entry.identity?))
                })
                .collect::<Option<Vec<_>>>();
            (
                GroupScope {
                    entries: Arc::downgrade(&browser.entries),
                    tab: browser.tabs.active_id(),
                    scan_epoch: browser.comparison_scan_epoch,
                    selected,
                },
                items,
            )
        };
        let Some(items) = items else {
            status.set_text("无法核对所选项目的身份，请刷新后重试。");
            return;
        };
        if items
            .iter()
            .any(|(path, _)| device_release::is_preparing(path))
        {
            status.set_text(device_release::PREPARING);
            return;
        }
        let operations = state.borrow().copy_operations.clone();
        if let [(path, identity)] = items.as_slice() {
            if !show(
                &app,
                Some(window.upcast_ref()),
                path,
                Some(*identity),
                operations,
            ) {
                status.set_text(NO_ROOM);
            }
            return;
        }
        if !has_room(&app, 1) {
            status.set_text(NO_ROOM);
            return;
        }

        let (paths, identities): (Vec<_>, Vec<_>) = items.into_iter().unzip();
        let (window, status, selection, state, current_read) = (
            window.downgrade(),
            status.downgrade(),
            selection.downgrade(),
            Rc::downgrade(&state),
            Rc::downgrade(&read),
        );
        read.replace(Some(glib::spawn_future_local(async move {
            let result =
                glib::future_with_timeout(Duration::from_secs(6), read_properties(paths)).await;
            if let Some(read) = current_read.upgrade() {
                read.take();
            }
            let (Some(window), Some(status), Some(selection), Some(state)) = (
                window.upgrade(),
                status.upgrade(),
                selection.upgrade(),
                state.upgrade(),
            ) else {
                return;
            };
            if !window.is_visible()
                || crate::comparison::has_focus(&window)
                || !scope.current(&state.borrow(), &selection)
            {
                return;
            }
            let items = match result {
                Ok(Ok(items)) => items,
                Ok(Err((path, error))) => {
                    let path = crate::trash_ui::display_path(path.as_os_str());
                    status.set_text(&format!("无法读取属性：{path}\n{error}"));
                    return;
                }
                Err(_) => {
                    status.set_text("读取所选项目的属性超时。");
                    return;
                }
            };
            if items
                .iter()
                .any(|(path, _)| device_release::is_preparing(path))
            {
                status.set_text(device_release::PREPARING);
            } else if items
                .iter()
                .zip(identities)
                .any(|((_, info), expected)| !identity_matches(info, expected))
            {
                status.set_text(CHANGED);
            } else if let Some(app) = window.application()
                && !show_resolved(&app, Some(window.upcast_ref()), items, operations)
            {
                status.set_text(NO_ROOM);
            }
        })));
    });
    window.add_action(&action);
    if let Some(app) = window.application() {
        app.set_accels_for_action("win.item-properties", &["<Alt>Return"]);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[ignore = "requires a private GTK display"]
    fn grouped_properties_keep_native_paths_paired_with_their_details() {
        use std::{ffi::OsStr, os::unix::ffi::OsStrExt};

        fn labels(widget: &gtk::Widget, found: &mut Vec<(String, String)>) {
            if let Some(label) = widget.downcast_ref::<gtk::Label>() {
                let name = label.widget_name();
                if matches!(
                    name.as_str(),
                    "jwm-files-property-path" | "jwm-files-property-detail"
                ) {
                    found.push((name.to_string(), label.text().to_string()));
                }
            }
            let mut child = widget.first_child();
            while let Some(widget) = child {
                child = widget.next_sibling();
                labels(&widget, found);
            }
        }

        gtk::init().unwrap();
        let app = gtk::Application::builder()
            .application_id("org.jwm.Files.GroupedPropertiesTest")
            .flags(gio::ApplicationFlags::NON_UNIQUE)
            .build();
        app.register(gio::Cancellable::NONE).unwrap();
        let regular = gio::FileInfo::new();
        regular.set_file_type(gio::FileType::Regular);
        regular.set_size(73);
        let link = gio::FileInfo::new();
        link.set_file_type(gio::FileType::SymbolicLink);
        link.set_symlink_target(OsStr::from_bytes(b"missing-\x81"));
        assert!(show_resolved(
            &app,
            None,
            vec![
                (PathBuf::from(OsStr::from_bytes(b"/tmp/raw-\x80")), regular),
                (PathBuf::from("/tmp/raw-�"), link),
            ],
            Arc::new(copy_operations::Client::for_profile(
                Path::new("/tmp"),
                None
            )),
        ));
        assert_eq!(app.windows().len(), 1);
        let panel = app.windows().pop().unwrap();
        let mut rows = Vec::new();
        labels(panel.upcast_ref(), &mut rows);
        assert_eq!(
            rows.iter()
                .map(|(name, _)| name.as_str())
                .collect::<Vec<_>>(),
            [
                "jwm-files-property-path",
                "jwm-files-property-detail",
                "jwm-files-property-path",
                "jwm-files-property-detail",
            ]
        );
        assert_eq!(rows[0].1, r"/tmp/raw-\x80");
        assert!(rows[1].1.contains("大小：73 字节"));
        assert_eq!(rows[2].1, "/tmp/raw-�");
        assert_eq!(rows[3].1, "类型：符号链接\n链接指向：missing-\\x81");
        panel.close();
    }

    #[test]
    fn resolved_properties_preserve_native_order_and_do_not_follow_dangling_links() {
        use std::ffi::OsStr;
        use std::os::unix::ffi::OsStrExt;
        let root = std::env::temp_dir().join(format!(
            "jwm-properties-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir(&root).unwrap();
        struct Cleanup(PathBuf);
        impl Drop for Cleanup {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }
        let _cleanup = Cleanup(root.clone());
        let raw = root.join(OsStr::from_bytes(b"raw-\x80"));
        let link = root.join("dangling");
        std::fs::write(&raw, b"payload").unwrap();
        std::os::unix::fs::symlink(OsStr::from_bytes(b"missing-\x81"), &link).unwrap();
        let context = glib::MainContext::new();
        let items = context
            .block_on(read_properties(vec![link.clone(), raw.clone()]))
            .unwrap();
        assert_eq!(items[0].0, link);
        assert_eq!(items[1].0, raw);
        assert_eq!(items[0].1.file_type(), gio::FileType::SymbolicLink);
        assert!(render(&items[0].1).contains("missing-\\x81"));
        assert!(crate::trash_ui::display_path(items[1].0.as_os_str()).ends_with("raw-\\x80"));
        assert_eq!(items[1].1.file_type(), gio::FileType::Regular);
        assert!(render(&items[1].1).contains("大小：7 字节"));
        let missing = root.join(OsStr::from_bytes(b"absent-\x82"));
        let (failed_path, _) = context
            .block_on(read_properties(vec![raw, missing.clone()]))
            .unwrap_err();
        assert_eq!(failed_path, missing);
    }

    #[test]
    fn metadata_rendering_distinguishes_link_kind_and_mismatched_identity() {
        let info = gio::FileInfo::new();
        info.set_file_type(gio::FileType::SymbolicLink);
        info.set_symlink_target("missing-target");
        info.set_size(14);
        info.set_attribute_uint32("unix::device", 7);
        info.set_attribute_uint64("unix::inode", 52);
        info.set_attribute_uint32("unix::mode", 0o120755);
        assert!(identity_matches(
            &info,
            FileIdentity {
                device: 7,
                inode: 52
            }
        ));
        assert!(!identity_matches(
            &info,
            FileIdentity {
                device: 7,
                inode: 53
            }
        ));
        let text = render(&info);
        assert!(text.contains("类型：符号链接"));
        assert!(text.contains("链接指向：missing-target"));
        assert!(text.contains("权限：0755"));
        assert!(text.contains("rwxr-xr-x"));
        assert!(
            !text.contains("大小："),
            "a link is not the target's file size"
        );
        assert_eq!(format_symbolic_mode(0o0644), "rw-r--r--");
        assert_eq!(format_symbolic_mode(0o4755), "rwsr-xr-x");
        assert_eq!(format_symbolic_mode(0o2640), "rw-r-S---");
        assert_eq!(format_symbolic_mode(0o1777), "rwxrwxrwt");
        let large = gio::FileInfo::new();
        large.set_file_type(gio::FileType::Regular);
        large.set_size(4096);
        let rendered = render(&large);
        assert!(rendered.contains("大小：4096 字节（"));
    }
}

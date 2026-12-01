//! Safe Unix permission editing inside the file properties window.
use crate::{device_release, wake::Completion};
use gtk4::{self as gtk, gio, glib, prelude::*};
use jwm_file_core::{FileIdentity, PermissionError, set_permissions_at};
use std::{
    cell::{Cell, RefCell},
    path::{Path, PathBuf},
    rc::{Rc, Weak},
    sync::mpsc,
};

struct Work {
    path: PathBuf,
    completion: Completion,
}

thread_local! {
    static ACTIVE: RefCell<Vec<Weak<Work>>> = const { RefCell::new(Vec::new()) };
}

pub(super) fn device_paths() -> Vec<PathBuf> {
    ACTIVE.with_borrow(|active| {
        active
            .iter()
            .filter_map(Weak::upgrade)
            .map(|work| work.path.clone())
            .collect()
    })
}

pub(super) fn release_on_mount(under: &dyn Fn(&Path) -> bool) -> Vec<mpsc::Receiver<()>> {
    ACTIVE.with_borrow(|active| {
        active
            .iter()
            .filter_map(Weak::upgrade)
            .filter(|work| under(&work.path))
            .map(|work| work.completion.wait())
            .collect()
    })
}

const BITS: [(u32, &str); 9] = [
    (0o400, "jwm-files-perm-u-r"),
    (0o200, "jwm-files-perm-u-w"),
    (0o100, "jwm-files-perm-u-x"),
    (0o040, "jwm-files-perm-g-r"),
    (0o020, "jwm-files-perm-g-w"),
    (0o010, "jwm-files-perm-g-x"),
    (0o004, "jwm-files-perm-o-r"),
    (0o002, "jwm-files-perm-o-w"),
    (0o001, "jwm-files-perm-o-x"),
];

pub(super) struct Section {
    path: PathBuf,
    identity: Cell<Option<FileIdentity>>,
    special_bits: Cell<u32>,
    committed_rwx: Cell<u32>,
    syncing: Cell<bool>,
    busy: Cell<bool>,
    closed: Cell<bool>,
    container: gtk::Box,
    exec_check: gtk::CheckButton,
    checks: [gtk::CheckButton; 9],
    preview: gtk::Label,
    apply: gtk::Button,
    status: gtk::Label,
    detail: glib::WeakRef<gtk::Label>,
}

fn replace_permission_line(detail: &gtk::Label, new_mode: u32) {
    let symbolic = crate::properties_ui::format_symbolic_mode(new_mode);
    let replacement = format!("权限：{new_mode:04o}（{symbolic}）");
    let current = detail.text();
    let mut updated = Vec::new();
    let mut replaced = false;
    for line in current.lines() {
        if line.starts_with("权限：") {
            updated.push(replacement.clone());
            replaced = true;
        } else {
            updated.push(line.to_owned());
        }
    }
    if replaced {
        detail.set_text(&updated.join("\n"));
    }
}

impl Section {
    pub(super) fn attach(
        panel: &gtk::Window,
        layout: &gtk::Box,
        path: &Path,
        detail: &gtk::Label,
    ) -> Rc<Self> {
        let container = gtk::Box::new(gtk::Orientation::Vertical, 6);
        container.set_widget_name("jwm-files-permissions-section");
        container.add_css_class("jwm-permissions-section");
        container.set_visible(false);

        let exec_check = gtk::CheckButton::with_label("允许作为程序执行");
        exec_check.set_widget_name("jwm-files-permissions-exec");
        exec_check.set_halign(gtk::Align::Start);
        exec_check.set_visible(false);
        container.append(&exec_check);

        let grid = gtk::Grid::new();
        grid.add_css_class("jwm-permissions-grid");
        grid.set_row_spacing(4);
        grid.set_column_spacing(12);
        for (col, heading) in [(1, "读取"), (2, "写入"), (3, "执行")] {
            let label = gtk::Label::new(Some(heading));
            label.add_css_class("dim-label");
            grid.attach(&label, col, 0, 1, 1);
        }
        for (row, role) in [(1, "所有者"), (2, "用户组"), (3, "其他用户")] {
            let label = gtk::Label::new(Some(role));
            label.set_xalign(0.0);
            grid.attach(&label, 0, row, 1, 1);
        }
        let checks = std::array::from_fn(|index| {
            let check = gtk::CheckButton::new();
            check.set_widget_name(BITS[index].1);
            check.set_halign(gtk::Align::Center);
            let row = (index / 3) as i32 + 1;
            let col = (index % 3) as i32 + 1;
            grid.attach(&check, col, row, 1, 1);
            check
        });

        let expander = gtk::Expander::new(Some("高级权限设置"));
        expander.set_widget_name("jwm-files-permissions-expander");
        expander.set_child(Some(&grid));
        container.append(&expander);

        let action_row = gtk::Box::new(gtk::Orientation::Horizontal, 8);
        let preview = gtk::Label::new(None);
        preview.set_widget_name("jwm-files-permissions-preview");
        preview.add_css_class("monospace");
        preview.add_css_class("dim-label");
        preview.set_xalign(0.0);
        preview.set_hexpand(true);
        action_row.append(&preview);

        let apply = gtk::Button::with_label("应用权限");
        apply.set_widget_name("jwm-files-permissions-apply");
        apply.add_css_class("suggested-action");
        apply.set_sensitive(false);
        action_row.append(&apply);
        container.append(&action_row);

        let status = gtk::Label::new(None);
        status.set_widget_name("jwm-files-permissions-status");
        status.add_css_class("dim-label");
        status.set_xalign(0.0);
        status.set_wrap(true);
        status.set_visible(false);
        container.append(&status);

        layout.append(&container);

        let section = Rc::new(Self {
            path: path.to_path_buf(),
            identity: Cell::new(None),
            special_bits: Cell::new(0),
            committed_rwx: Cell::new(0),
            syncing: Cell::new(false),
            busy: Cell::new(false),
            closed: Cell::new(false),
            container,
            exec_check,
            checks,
            preview,
            apply,
            status,
            detail: detail.downgrade(),
        });

        section.exec_check.connect_toggled({
            let weak = Rc::downgrade(&section);
            move |check| {
                let Some(section) = weak.upgrade() else {
                    return;
                };
                if section.syncing.get() {
                    return;
                }
                section.syncing.set(true);
                let exec = check.is_active();
                // Enabling sets owner execute (u+x); disabling clears all execute bits.
                section.checks[2].set_active(exec);
                if !exec {
                    section.checks[5].set_active(false);
                    section.checks[8].set_active(false);
                }
                section.syncing.set(false);
                section.refresh_preview();
            }
        });

        for check in &section.checks {
            let weak = Rc::downgrade(&section);
            check.connect_toggled(move |_| {
                let Some(section) = weak.upgrade() else {
                    return;
                };
                if section.syncing.get() {
                    return;
                }
                section.syncing.set(true);
                let any_exec = section.checks[2].is_active()
                    || section.checks[5].is_active()
                    || section.checks[8].is_active();
                section.exec_check.set_active(any_exec);
                section.syncing.set(false);
                section.refresh_preview();
            });
        }

        section.apply.connect_clicked({
            let weak = Rc::downgrade(&section);
            move |_| {
                if let Some(section) = weak.upgrade() {
                    section.submit();
                }
            }
        });

        panel.connect_close_request({
            let weak = Rc::downgrade(&section);
            move |_| {
                if let Some(section) = weak.upgrade() {
                    section.closed.set(true);
                }
                glib::Propagation::Proceed
            }
        });
        panel.connect_destroy({
            let section = section.clone();
            move |_| section.closed.set(true)
        });
        section
    }

    pub(super) fn enable(&self, identity: FileIdentity, mode: u32, is_regular: bool) {
        if self.closed.get() {
            return;
        }
        let rwx = mode & 0o0777;
        self.identity.set(Some(identity));
        self.special_bits.set(mode & 0o7000);
        self.committed_rwx.set(rwx);
        self.exec_check.set_visible(is_regular);
        self.syncing.set(true);
        for (check, (bit, _)) in self.checks.iter().zip(BITS) {
            check.set_active(rwx & bit != 0);
        }
        self.exec_check.set_active(rwx & 0o111 != 0);
        self.syncing.set(false);
        self.refresh_preview();
        self.container.set_visible(true);
    }

    fn selected_rwx(&self) -> u32 {
        let mut bits = 0u32;
        for (check, (bit, _)) in self.checks.iter().zip(BITS) {
            if check.is_active() {
                bits |= bit;
            }
        }
        bits
    }

    fn refresh_preview(&self) {
        let rwx = self.selected_rwx();
        let full = self.special_bits.get() | rwx;
        let symbolic = crate::properties_ui::format_symbolic_mode(full);
        self.preview
            .set_text(&format!("目标权限：{full:04o}（{symbolic}）"));
        let dirty = rwx != self.committed_rwx.get();
        self.apply.set_sensitive(dirty && !self.busy.get());
    }

    fn submit(self: &Rc<Self>) {
        if self.closed.get() || self.busy.get() {
            return;
        }
        let Some(identity) = self.identity.get() else {
            return;
        };
        if device_release::is_preparing(&self.path) {
            self.status.set_text(device_release::PREPARING);
            self.status.set_visible(true);
            return;
        }
        let target_rwx = self.selected_rwx();
        if target_rwx == self.committed_rwx.get() {
            return;
        }
        let work = Rc::new(Work {
            path: self.path.clone(),
            completion: Completion::default(),
        });
        ACTIVE.with_borrow_mut(|active| {
            active.retain(|item| item.strong_count() > 0);
            active.push(Rc::downgrade(&work));
        });
        self.busy.set(true);
        self.apply.set_sensitive(false);
        self.status.set_text("正在应用权限…");
        self.status.set_visible(true);

        let weak = Rc::downgrade(self);
        let path = self.path.clone();
        glib::spawn_future_local(async move {
            let result =
                gio::spawn_blocking(move || set_permissions_at(&path, identity, target_rwx)).await;
            work.completion.finish();
            let Some(section) = weak.upgrade() else {
                return;
            };
            section.busy.set(false);
            if section.closed.get() {
                return;
            }
            match result {
                Ok(Ok(actual_mode)) => {
                    section.special_bits.set(actual_mode & 0o7000);
                    section.committed_rwx.set(actual_mode & 0o0777);
                    section.syncing.set(true);
                    for (check, (bit, _)) in section.checks.iter().zip(BITS) {
                        check.set_active(actual_mode & bit != 0);
                    }
                    section.exec_check.set_active(actual_mode & 0o111 != 0);
                    section.syncing.set(false);
                    section.refresh_preview();
                    let symbolic = crate::properties_ui::format_symbolic_mode(actual_mode);
                    section
                        .status
                        .set_text(&format!("已更新权限：{actual_mode:04o}（{symbolic}）"));
                    if let Some(detail) = section.detail.upgrade() {
                        replace_permission_line(&detail, actual_mode);
                    }
                }
                Ok(Err(error)) => {
                    let message = match error {
                        PermissionError::Changed => "目标项目已变化，请重新打开属性。".to_owned(),
                        PermissionError::NotOwned => "只有文件所有者可以修改权限。".to_owned(),
                        PermissionError::Unsupported => {
                            "仅支持修改普通文件和目录的权限。".to_owned()
                        }
                        PermissionError::InvalidMode => "权限位无效。".to_owned(),
                        PermissionError::Io(io) => format!("无法修改权限：{io}"),
                    };
                    section.status.set_text(&message);
                    section.refresh_preview();
                }
                Err(_) => {
                    section.status.set_text("权限修改未返回结果。");
                    section.refresh_preview();
                }
            }
        });
    }
}

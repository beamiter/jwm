//! Safe Unix permission editing inside the file properties window.
use crate::{copy_operations, device_release, wake::Completion};
use gtk4::{self as gtk, gio, glib, prelude::*};
use jwm_file_core::{
    DirectoryHandle, FileIdentity, PermissionError, PermissionEvidence, PermissionReceipt,
    PermissionTarget,
};
use std::{
    cell::{Cell, RefCell},
    path::{Path, PathBuf},
    rc::{Rc, Weak},
    sync::{Arc, mpsc},
};

struct Work {
    path: PathBuf,
    completion: Completion,
}

thread_local! {
    static ACTIVE: RefCell<Vec<Weak<Work>>> = const { RefCell::new(Vec::new()) };
    static SECTIONS: RefCell<Vec<Weak<Section>>> = const { RefCell::new(Vec::new()) };
}

pub(super) fn device_paths() -> Vec<PathBuf> {
    let mut paths = ACTIVE.with_borrow(|active| {
        active
            .iter()
            .filter_map(Weak::upgrade)
            .map(|work| work.path.clone())
            .collect::<Vec<_>>()
    });
    SECTIONS.with_borrow(|sections| {
        for section in sections.iter().filter_map(Weak::upgrade) {
            if section.receipt.borrow().is_some() && !paths.contains(&section.path) {
                paths.push(section.path.clone());
            }
        }
    });
    paths
}

pub(super) fn release_on_mount(under: &dyn Fn(&Path) -> bool) -> Vec<mpsc::Receiver<()>> {
    SECTIONS.with_borrow(|sections| {
        for section in sections
            .iter()
            .filter_map(Weak::upgrade)
            .filter(|section| under(&section.path))
        {
            section.receipt.borrow_mut().take();
        }
    });
    ACTIVE.with_borrow(|active| {
        active
            .iter()
            .filter_map(Weak::upgrade)
            .filter(|work| under(&work.path))
            .map(|work| work.completion.wait())
            .collect()
    })
}

struct CompletedWork(Rc<Work>);
impl Drop for CompletedWork {
    fn drop(&mut self) {
        self.0.completion.finish();
    }
}

struct SavedPermission {
    receipt: PermissionReceipt,
    notice: Option<String>,
}

enum ApplyError {
    Permission(PermissionError),
    Journal(String),
}

fn apply_recorded(
    operations: &copy_operations::Client,
    path: &Path,
    identity: FileIdentity,
    rwx: u32,
) -> Result<SavedPermission, ApplyError> {
    use jwm_file_ops::{
        Destination, FileReference, MutationEffect, MutationExecution, NamespaceOutput,
        OperationIntent, OperationKind,
    };
    use std::os::unix::fs::MetadataExt;
    let target = PermissionTarget::open(path, identity).map_err(ApplyError::Permission)?;
    let recorded_path = target.recorded_path().to_path_buf();
    let location = recorded_path
        .parent()
        .zip(recorded_path.file_name())
        .map(|(path, name)| DirectoryHandle::open(path).map(|parent| (parent, name.to_os_string())))
        .transpose()
        .map_err(|error| ApplyError::Permission(PermissionError::Io(error)))?;
    let destination = location.as_ref().map(|(parent, name)| Destination {
        directory: FileReference {
            path: recorded_path.parent().unwrap().to_path_buf(),
            identity: parent.identity(),
        },
        name: Some(name.clone()),
    });
    let intent = OperationIntent {
        kind: OperationKind::SetPermissions,
        sources: vec![FileReference {
            path: recorded_path.clone(),
            identity,
        }],
        destination,
    };
    let gate = format!(
        "permissions before={:04o} requested={:04o} requested_rwx={rwx:04o}",
        target.before_mode(),
        (target.before_mode() & 0o7000) | rwx
    );
    let saved = operations
        .run_mutation_recording(intent, &gate, || {
            let result = target.apply(rwx);
            let (effect, detail, output) = match &result {
                Ok(receipt) => {
                    let actual = receipt
                        .actual_mode
                        .map_or_else(|| "unknown".to_owned(), |mode| format!("{mode:04o}"));
                    let mut detail = format!(
                        "permissions before={:04o} requested={:04o} observed={actual}",
                        receipt.before_mode, receipt.requested_mode
                    );
                    let matches = std::fs::symlink_metadata(&recorded_path).is_ok_and(|metadata| {
                        metadata.dev() == identity.device
                            && metadata.ino() == identity.inode
                            && Some(metadata.mode() & 0o7777) == receipt.actual_mode
                    });
                    let route = matches
                        && location.as_ref().is_none_or(|(parent, _)| {
                            DirectoryHandle::open(recorded_path.parent().unwrap())
                                .is_ok_and(|current| current.identity() == parent.identity())
                        });
                    let output = route
                        .then(|| {
                            location.as_ref().map(|(_, name)| NamespaceOutput {
                                name: name.clone(),
                                identity,
                            })
                        })
                        .flatten();
                    let effect = if receipt.is_synced() && route {
                        MutationEffect::Completed
                    } else {
                        MutationEffect::NeedsReview
                    };
                    match &receipt.evidence {
                        PermissionEvidence::Synced => {}
                        PermissionEvidence::ChangeUnconfirmed(error) => detail.push_str(&format!(
                            "; permission syscall outcome unconfirmed: {error}"
                        )),
                        PermissionEvidence::SyncUnconfirmed(error) => {
                            detail.push_str(&format!("; inode sync unconfirmed: {error}"))
                        }
                        PermissionEvidence::ObservationUnconfirmed(error) => {
                            detail.push_str(&format!("; post-condition unconfirmed: {error}"))
                        }
                    }
                    if !route {
                        detail.push_str("; selected path requires review");
                    }
                    (effect, detail, output)
                }
                Err(error) => (MutationEffect::Unchanged, error.to_string(), None),
            };
            (
                MutationExecution {
                    value: result,
                    effect,
                    detail,
                },
                output,
            )
        })
        .map_err(ApplyError::Journal)?;
    let mut notice = matches!(saved.execution.effect, MutationEffect::NeedsReview).then(|| {
        format!(
            "操作 #{} 的权限持久化或后置状态尚未确认：{}。请核对文件操作记录，避免直接重试。",
            saved.id.0, saved.execution.detail
        )
    });
    if let Some(error) = saved.record_error {
        let text = format!(
            "操作 #{} 的最终记录未确认：{error}。请核对文件操作记录。",
            saved.id.0
        );
        if let Some(notice) = notice.as_mut() {
            notice.push(' ');
            notice.push_str(&text);
        } else {
            notice = Some(text);
        }
    }
    saved
        .execution
        .value
        .map(|receipt| SavedPermission { receipt, notice })
        .map_err(ApplyError::Permission)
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
    operations: Arc<copy_operations::Client>,
    receipt: RefCell<Option<PermissionReceipt>>,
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
        operations: Arc<copy_operations::Client>,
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
            operations,
            receipt: RefCell::new(None),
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
        SECTIONS.with_borrow_mut(|sections| {
            sections.retain(|section| section.strong_count() > 0);
            sections.push(Rc::downgrade(&section));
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
        let operations = self.operations.clone();
        glib::spawn_future_local(async move {
            let result = gio::spawn_blocking(move || {
                apply_recorded(&operations, &path, identity, target_rwx)
            })
            .await;
            let _completed = CompletedWork(work);
            let Some(section) = weak.upgrade() else {
                return;
            };
            section.busy.set(false);
            if section.closed.get() {
                return;
            }
            match result {
                Ok(Ok(saved)) => {
                    let Some(actual_mode) = saved.receipt.actual_mode else {
                        section.status.set_text(saved.notice.as_deref().unwrap_or(
                            "权限变更后的状态未能确认，请核对文件操作记录并重新打开属性。",
                        ));
                        if !device_release::is_preparing(&section.path) {
                            section.receipt.replace(Some(saved.receipt));
                        }
                        section.identity.set(None);
                        section.refresh_preview();
                        section.apply.set_sensitive(false);
                        return;
                    };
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
                    let applied = matches!(
                        saved.receipt.evidence,
                        PermissionEvidence::Synced | PermissionEvidence::SyncUnconfirmed(_)
                    );
                    let prefix = if applied {
                        "已更新权限"
                    } else {
                        "当前观察到权限"
                    };
                    let retain =
                        saved.notice.is_some() && !device_release::is_preparing(&section.path);
                    let mut message = format!("{prefix}：{actual_mode:04o}（{symbolic}）");
                    if let Some(notice) = saved.notice {
                        message.push(' ');
                        message.push_str(&notice);
                    }
                    section.status.set_text(&message);
                    section.receipt.replace(retain.then_some(saved.receipt));
                    if let Some(detail) = section.detail.upgrade() {
                        replace_permission_line(&detail, actual_mode);
                    }
                }
                Ok(Err(error)) => {
                    let message = match error {
                        ApplyError::Journal(message) => message,
                        ApplyError::Permission(PermissionError::Changed) => {
                            "目标项目已变化，请重新打开属性。".to_owned()
                        }
                        ApplyError::Permission(PermissionError::NotOwned) => {
                            "只有文件所有者可以修改权限。".to_owned()
                        }
                        ApplyError::Permission(PermissionError::Unsupported) => {
                            "仅支持修改普通文件和目录的权限。".to_owned()
                        }
                        ApplyError::Permission(PermissionError::InvalidMode) => {
                            "权限位无效。".to_owned()
                        }
                        ApplyError::Permission(PermissionError::Io(io)) => {
                            format!("无法修改权限：{io}")
                        }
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        fs,
        os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt, symlink},
        time::{Duration, Instant, SystemTime, UNIX_EPOCH},
    };

    struct Fixture(PathBuf);

    impl Fixture {
        fn new() -> Self {
            let nonce = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos();
            let root = std::env::temp_dir()
                .join(format!("jwm-permissions-ui-{}-{nonce}", std::process::id()));
            fs::DirBuilder::new().mode(0o700).create(&root).unwrap();
            Self(root)
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            if let Ok(entries) = fs::read_dir(&self.0) {
                for entry in entries.flatten() {
                    if entry.file_type().is_ok_and(|kind| kind.is_dir()) {
                        let _ =
                            fs::set_permissions(entry.path(), fs::Permissions::from_mode(0o700));
                    }
                }
            }
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[track_caller]
    fn until(mut ready: impl FnMut() -> bool, reason: &str) {
        let deadline = Instant::now() + Duration::from_secs(10);
        while !ready() {
            assert!(
                Instant::now() < deadline,
                "permissions UI acceptance timed out: {reason}"
            );
            for _ in 0..16 {
                if !glib::MainContext::default().iteration(false) {
                    break;
                }
            }
            std::thread::sleep(Duration::from_millis(4));
        }
    }

    fn descendants(widget: &gtk::Widget) -> Vec<gtk::Widget> {
        let mut found = vec![widget.clone()];
        let mut child = widget.first_child();
        while let Some(widget) = child {
            child = widget.next_sibling();
            found.extend(descendants(&widget));
        }
        found
    }

    fn named<T: IsA<gtk::Widget>>(root: &gtk::Widget, name: &str) -> T {
        descendants(root)
            .into_iter()
            .find(|widget| widget.widget_name() == name)
            .and_then(|widget| widget.downcast::<T>().ok())
            .unwrap_or_else(|| panic!("missing widget {name}"))
    }

    fn mode(path: &Path) -> u32 {
        fs::symlink_metadata(path).unwrap().mode() & 0o7777
    }

    fn identity(path: &Path) -> FileIdentity {
        let metadata = fs::symlink_metadata(path).unwrap();
        FileIdentity {
            device: metadata.dev(),
            inode: metadata.ino(),
        }
    }

    struct Properties {
        panel: gtk::Window,
        section: gtk::Box,
        exec: gtk::CheckButton,
        expander: gtk::Expander,
        checks: [gtk::CheckButton; 9],
        apply: gtk::Button,
        status: gtk::Label,
        detail: gtk::Label,
        preview: gtk::Label,
    }

    impl Properties {
        fn open(app: &gtk::Application, path: &Path) -> Self {
            assert!(crate::properties_ui::show(
                app,
                None,
                path,
                Some(identity(path)),
                Arc::new(copy_operations::Client::for_profile(
                    path.parent().unwrap(),
                    Some(path.parent().unwrap().join("operation-state"))
                ))
            ));
            let panel = app
                .windows()
                .into_iter()
                .find(|window| {
                    window.is_visible()
                        && window.title().as_deref() == Some("JWM Files · Properties")
                })
                .unwrap();
            let detail: gtk::Label = named(panel.upcast_ref(), "jwm-files-property-detail");
            until(
                || panel.is_mapped() && !detail.text().contains("正在读取属性"),
                "native Properties metadata loaded",
            );
            // GtkExpander keeps its child unparented while collapsed. Locate
            // the real grid through the expander rather than the panel tree.
            let expander: gtk::Expander =
                named(panel.upcast_ref(), "jwm-files-permissions-expander");
            let grid = expander.child().expect("advanced permission grid");
            Self {
                section: named(panel.upcast_ref(), "jwm-files-permissions-section"),
                exec: named(panel.upcast_ref(), "jwm-files-permissions-exec"),
                checks: std::array::from_fn(|index| named(&grid, BITS[index].1)),
                expander,
                apply: named(panel.upcast_ref(), "jwm-files-permissions-apply"),
                status: named(panel.upcast_ref(), "jwm-files-permissions-status"),
                preview: named(panel.upcast_ref(), "jwm-files-permissions-preview"),
                detail,
                panel,
            }
        }

        fn select(&self, rwx: u32) {
            self.expander.set_expanded(true);
            for (check, (bit, _)) in self.checks.iter().zip(BITS) {
                check.set_active(rwx & bit != 0);
            }
        }

        fn apply_and_wait(&self, path: &Path, expected: u32) {
            assert!(self.apply.is_sensitive());
            self.apply.emit_clicked();
            assert!(!self.apply.is_sensitive());
            assert_eq!(self.status.text(), "正在应用权限…");
            until(
                || {
                    self.status
                        .text()
                        .starts_with(&format!("已更新权限：{expected:04o}"))
                },
                "permission result delivered to native controls",
            );
            assert_eq!(mode(path), expected);
            assert!(
                self.detail
                    .text()
                    .contains(&format!("权限：{expected:04o}"))
            );
            assert!(
                self.preview
                    .text()
                    .contains(&format!("目标权限：{expected:04o}"))
            );
            assert!(!self.apply.is_sensitive());
            for (check, (bit, _)) in self.checks.iter().zip(BITS) {
                assert_eq!(check.is_active(), expected & bit != 0);
            }
        }

        fn close(&self) {
            self.panel.close();
            until(|| !self.panel.is_visible(), "Properties closed");
        }
    }

    #[test]
    #[ignore = "requires an unprivileged process and private GTK display; run in its own process"]
    fn native_properties_permissions_restore_zero_reject_stale_and_links_and_close_safely() {
        assert_ne!(
            jwm_file_core::current_effective_uid(),
            0,
            "0000 recovery must be checked without root DAC bypass"
        );
        gtk::init().unwrap();
        let fixture = Fixture::new();
        let app = gtk::Application::builder()
            .application_id("org.jwm.Files.PermissionsAcceptance")
            .flags(gio::ApplicationFlags::NON_UNIQUE)
            .build();
        app.register(gio::Cancellable::NONE).unwrap();

        let script = fixture.0.join("tool.sh");
        fs::write(&script, b"#!/bin/sh\n").unwrap();
        fs::set_permissions(&script, fs::Permissions::from_mode(0o644)).unwrap();
        let props = Properties::open(&app, &script);
        assert!(props.section.is_visible() && props.exec.is_visible());
        assert!(!props.exec.is_active() && !props.apply.is_sensitive());
        props.exec.set_active(true);
        props.apply_and_wait(&script, 0o744);
        props.select(0o755);
        props.apply_and_wait(&script, 0o755);
        props.exec.set_active(false);
        props.apply_and_wait(&script, 0o644);
        props.select(0);
        props.apply_and_wait(&script, 0);
        assert_eq!(
            fs::File::open(&script).unwrap_err().kind(),
            std::io::ErrorKind::PermissionDenied
        );
        props.select(0o600);
        props.apply_and_wait(&script, 0o600);
        props.close();

        let directory = fixture.0.join("locked-directory");
        fs::create_dir(&directory).unwrap();
        fs::set_permissions(&directory, fs::Permissions::from_mode(0o000)).unwrap();
        let props = Properties::open(&app, &directory);
        assert!(props.section.is_visible());
        assert!(!props.exec.is_visible());
        assert!(props.detail.text().contains("权限：0000"));
        props.select(0o700);
        props.apply_and_wait(&directory, 0o700);
        props.close();

        // An execute-only inode cannot be reopened for an exact fsync. The
        // applied mode remains observable, while its journal stays uncertain.
        use std::os::unix::ffi::OsStrExt;
        let execute_name = std::ffi::OsStr::from_bytes(b"execute-only-\x80");
        let execute_only = fixture.0.join(execute_name);
        fs::write(&execute_only, b"exact execute-only inode").unwrap();
        fs::set_permissions(&execute_only, fs::Permissions::from_mode(0o100)).unwrap();
        let expected = identity(&execute_only);
        let props = Properties::open(&app, &execute_only);
        props.select(0o111);
        props.apply_and_wait(&execute_only, 0o111);
        assert!(props.status.text().contains("尚未确认"));
        assert!(device_paths().contains(&execute_only));
        let state = jwm_file_core::open_files_operation_state_root(
            Some(&fixture.0),
            Some(&fixture.0.join("operation-state")),
            false,
        )
        .unwrap();
        let reader = jwm_file_ops::OperationStore::open_existing(&state)
            .unwrap()
            .unwrap();
        let records = reader.list(jwm_file_ops::OperationId(0), 100).unwrap();
        assert_eq!(records.len(), 7);
        assert!(records[..6].iter().all(|record| record.intent.kind
            == jwm_file_ops::OperationKind::SetPermissions
            && record.state == jwm_file_ops::OperationState::Completed));
        let uncertain = records.last().unwrap();
        assert_eq!(uncertain.state, jwm_file_ops::OperationState::NeedsRecovery);
        assert_eq!(uncertain.effect, jwm_file_ops::EffectState::Uncertain);
        assert_eq!(uncertain.intent.sources[0].path, execute_only);
        assert_eq!(uncertain.intent.sources[0].identity, expected);
        assert_eq!(
            uncertain.namespace_output.as_ref().unwrap().name,
            execute_name
        );
        assert!(uncertain.detail.contains("observed=0111"));
        let history = reader.history(uncertain.id).unwrap();
        let gate = history
            .iter()
            .find(|event| event.state == jwm_file_ops::OperationState::Committing)
            .unwrap();
        assert!(gate.detail.contains("before=0100 requested=0111"));
        drop(reader);
        assert!(release_on_mount(&|path| path == execute_only).is_empty());
        assert!(!device_paths().contains(&execute_only));
        props.select(0o600);
        props.apply_and_wait(&execute_only, 0o600);
        assert!(!props.status.text().contains("尚未确认"));
        props.close();

        let stale = fixture.0.join("stale.txt");
        fs::write(&stale, b"original").unwrap();
        fs::set_permissions(&stale, fs::Permissions::from_mode(0o644)).unwrap();
        let props = Properties::open(&app, &stale);
        let original = fixture.0.join("original.txt");
        fs::rename(&stale, &original).unwrap();
        fs::write(&stale, b"replacement").unwrap();
        fs::set_permissions(&stale, fs::Permissions::from_mode(0o640)).unwrap();
        props.select(0o700);
        props.apply.emit_clicked();
        until(
            || props.status.text() == "目标项目已变化，请重新打开属性。",
            "stale identity reported as an error",
        );
        assert_eq!(mode(&stale), 0o640);
        assert_eq!(mode(&original), 0o644);
        assert!(!props.status.text().contains("已更新权限"));
        assert!(props.detail.text().contains("权限：0644"));
        assert!(props.apply.is_sensitive());
        props.close();

        let link = fixture.0.join("alias");
        symlink(&stale, &link).unwrap();
        let props = Properties::open(&app, &link);
        assert!(props.detail.text().contains("类型：符号链接"));
        assert!(!props.section.is_visible());
        assert!(!props.apply.is_sensitive());
        assert_eq!(mode(&stale), 0o640);
        props.close();

        let pending = fixture.0.join("close-during-apply.txt");
        fs::write(&pending, b"pending").unwrap();
        fs::set_permissions(&pending, fs::Permissions::from_mode(0o000)).unwrap();
        let props = Properties::open(&app, &pending);
        props.select(0o600);
        let detail_before = props.detail.text();
        props.apply.emit_clicked();
        assert_eq!(props.status.text(), "正在应用权限…");
        let mut receipts = release_on_mount(&|path| path == pending);
        assert_eq!(receipts.len(), 1);
        let receipt = receipts.pop().unwrap();
        // Close before the main context can deliver the worker result. Keep
        // widget references to check that the closed panel is not repainted.
        props.close();
        until(
            || receipt.try_recv().is_ok(),
            "closed panel still releases its permission worker",
        );
        assert_eq!(mode(&pending), 0o600);
        assert_eq!(props.status.text(), "正在应用权限…");
        assert_eq!(props.detail.text(), detail_before);
        assert!(!props.panel.is_visible());
        assert!(!device_paths().contains(&pending));
        let reader = jwm_file_ops::OperationStore::open_existing(&state)
            .unwrap()
            .unwrap();
        let records = reader.list(jwm_file_ops::OperationId(0), 100).unwrap();
        assert_eq!(records.len(), 9);
        assert_eq!(
            records
                .iter()
                .filter(|record| record.state == jwm_file_ops::OperationState::NeedsRecovery)
                .count(),
            1
        );
        assert!(
            records
                .last()
                .unwrap()
                .detail
                .contains("before=0000 requested=0600 observed=0600")
        );
        assert!(records.last().unwrap().namespace_output.is_some());

        println!(
            "GTK permissions: exact before/requested/post journal bits, execute-only sync uncertainty and pin release, 0000 restoration, stale identity and symlink rejection, closed-panel completion passed"
        );
    }
}

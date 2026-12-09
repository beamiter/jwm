//! Read-only duplicate file discovery by size, head/tail sample, and verified SHA-256 (Alt+D).
use crate::{Shared, browser_chrome, transfer_progress::format_bytes};
use futures_channel::oneshot;
use gtk4::{self as gtk, gdk, gio, glib, prelude::*};
use jwm_file_core::{
    Cancellation, FileIdentity, FileKind, PreviewError, PreviewSource, WalkOptions,
    display_native_name, open_indexed_preview, validate_indexed_regular, visit_local_index,
};
use std::{
    collections::{HashMap, HashSet},
    io::{Read, Seek, SeekFrom},
    path::{Path, PathBuf},
    rc::Rc,
    thread,
};

const TITLE: &str = "JWM Files · 重复文件发现（只读）";
const MAX_SCAN_ENTRIES: usize = 100_000;
const SAMPLE_BYTES: usize = 4096;

#[derive(Clone, Debug)]
pub(crate) struct DuplicateGroup {
    pub(crate) sha256_hex: String,
    pub(crate) bytes: u64,
    pub(crate) paths: Vec<PathBuf>,
}

impl DuplicateGroup {
    pub(crate) fn wasted_bytes(&self) -> u64 {
        self.bytes
            .saturating_mul(self.paths.len().saturating_sub(1) as u64)
    }
}

#[derive(Clone, Debug)]
pub(crate) struct DuplicateReport {
    pub(crate) scanned_files: usize,
    pub(crate) truncated: bool,
    pub(crate) groups: Vec<DuplicateGroup>,
}

impl DuplicateReport {
    pub(crate) fn total_wasted_bytes(&self) -> u64 {
        self.groups
            .iter()
            .fold(0u64, |acc, g| acc.saturating_add(g.wasted_bytes()))
    }

    pub(crate) fn duplicate_copies(&self) -> usize {
        self.groups
            .iter()
            .map(|g| g.paths.len().saturating_sub(1))
            .sum()
    }
}

fn fnv1a_update(mut hash: u64, data: &[u8]) -> u64 {
    for &b in data {
        hash ^= u64::from(b);
        hash = hash.wrapping_mul(0x100000001b3);
    }
    hash
}

fn quick_fingerprint(source: &PreviewSource, size: u64, cancel: &Cancellation) -> Option<u64> {
    cancel.check().ok()?;
    let mut file = source.clone_input().ok()?;
    let mut buf = [0u8; SAMPLE_BYTES];
    let head = usize::try_from(size.min(SAMPLE_BYTES as u64)).ok()?;
    file.read_exact(&mut buf[..head]).ok()?;
    let mut hash = fnv1a_update(0xcbf29ce484222325u64, &buf[..head]);
    if size > SAMPLE_BYTES as u64 {
        cancel.check().ok()?;
        file.seek(SeekFrom::Start(size - SAMPLE_BYTES as u64))
            .ok()?;
        file.read_exact(&mut buf).ok()?;
        hash = fnv1a_update(hash, &buf);
    }
    source.verify(cancel).ok()?;
    Some(hash)
}

struct Candidate {
    path: PathBuf,
    parent: FileIdentity,
    item: FileIdentity,
}

impl Candidate {
    fn open(
        &self,
        root: &Path,
        scope: FileIdentity,
        cancel: &Cancellation,
    ) -> Result<PreviewSource, PreviewError> {
        open_indexed_preview(root, scope, &self.path, self.parent, self.item, cancel)
    }
}

/// The indexed walk and both reads stay inside the selected, observed root.
pub(crate) fn find_duplicates(
    root: &Path,
    root_identity: FileIdentity,
    cancel: &Cancellation,
) -> Result<DuplicateReport, String> {
    let cancelled = || "扫描已取消。".to_owned();
    let active = || cancel.check().map_err(|_| cancelled());
    active()?;
    let mut by_size: HashMap<u64, Vec<Candidate>> = HashMap::new();
    let mut seen = HashSet::new();
    let mut scanned_files = 0usize;
    let summary = visit_local_index(
        root,
        root_identity,
        WalkOptions {
            entries: MAX_SCAN_ENTRIES,
            directories: 8_192,
            depth: 48,
            show_hidden: true,
        },
        cancel,
        |entry| {
            if entry.kind != FileKind::Regular {
                return;
            }
            scanned_files += 1;
            if entry.bytes == 0 || !seen.insert((entry.identity.device, entry.identity.inode)) {
                return;
            }
            by_size.entry(entry.bytes).or_default().push(Candidate {
                path: entry.relative.to_owned(),
                parent: entry.parent_identity,
                item: entry.identity,
            });
        },
    )
    .map_err(|err| {
        if cancel.check().is_err() {
            cancelled()
        } else {
            format!("无法读取目录：{err}")
        }
    })?;
    let mut truncated = summary.incomplete || summary.excluded_mounts != 0;
    let mut groups = Vec::new();
    for (size, candidates) in by_size {
        active()?;
        if candidates.len() < 2 {
            continue;
        }
        let mut by_sample: HashMap<_, Vec<_>> = HashMap::new();
        for item in candidates {
            active()?;
            let sample = item
                .open(root, root_identity, cancel)
                .ok()
                .filter(|source| source.version().byte_len() == size)
                .and_then(|source| {
                    quick_fingerprint(&source, size, cancel)
                        .map(|fingerprint| (fingerprint, source.version()))
                });
            if let Some((fingerprint, version)) = sample {
                by_sample
                    .entry(fingerprint)
                    .or_default()
                    .push((item, version));
            } else {
                truncated = true;
            }
        }
        for (_, sample_bucket) in by_sample {
            if sample_bucket.len() < 2 {
                continue;
            }
            let mut by_sha: HashMap<String, Vec<PathBuf>> = HashMap::new();
            for (item, version) in sample_bucket {
                active()?;
                let digest = item
                    .open(root, root_identity, cancel)
                    .ok()
                    .filter(|source| source.version() == version)
                    .and_then(|source| source.sha256(cancel).ok());
                if let Some(digest) = digest.filter(|digest| digest.bytes == size)
                    && validate_indexed_regular(
                        root,
                        root_identity,
                        &item.path,
                        item.parent,
                        item.item,
                        cancel,
                    )
                    .is_ok()
                {
                    by_sha
                        .entry(digest.hex())
                        .or_default()
                        .push(root.join(item.path));
                } else {
                    truncated = true;
                }
            }
            for (sha256_hex, mut paths) in by_sha {
                if paths.len() >= 2 {
                    paths.sort();
                    groups.push(DuplicateGroup {
                        sha256_hex,
                        bytes: size,
                        paths,
                    });
                }
            }
        }
    }
    active()?;

    groups.sort_by(|a, b| {
        b.wasted_bytes()
            .cmp(&a.wasted_bytes())
            .then_with(|| b.bytes.cmp(&a.bytes))
    });

    Ok(DuplicateReport {
        scanned_files,
        truncated,
        groups,
    })
}

fn kpi_card(title: &str, name: &str) -> (gtk::Box, gtk::Label) {
    let card = gtk::Box::new(gtk::Orientation::Vertical, 2);
    card.add_css_class("jwm-inspector-card");
    card.set_hexpand(true);
    let label = gtk::Label::new(Some(title));
    label.add_css_class("jwm-inspector-key");
    label.set_xalign(0.0);
    let value = gtk::Label::new(Some("—"));
    value.set_widget_name(name);
    value.add_css_class("title-3");
    value.add_css_class("jwm-numeric");
    value.set_xalign(0.0);
    card.append(&label);
    card.append(&value);
    (card, value)
}

fn show(
    parent: &gtk::ApplicationWindow,
    target_dir: PathBuf,
    root_identity: FileIdentity,
    navigate: Rc<dyn Fn(PathBuf)>,
) -> gtk::Window {
    let dialog = gtk::Window::builder()
        .title(TITLE)
        .transient_for(parent)
        .destroy_with_parent(true)
        .default_width(740)
        .default_height(540)
        .build();
    dialog.set_application(parent.application().as_ref());
    browser_chrome::style(&dialog);
    dialog.add_css_class("jwm-space-analyzer");
    dialog.set_widget_name("jwm-files-duplicate-finder");

    let root = gtk::Box::new(gtk::Orientation::Vertical, 10);
    root.set_margin_start(16);
    root.set_margin_end(16);
    root.set_margin_top(14);
    root.set_margin_bottom(14);

    let header = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    let path_label = gtk::Label::new(Some(&display_native_name(target_dir.as_os_str())));
    path_label.add_css_class("heading");
    path_label.set_xalign(0.0);
    path_label.set_hexpand(true);
    path_label.set_ellipsize(gtk::pango::EllipsizeMode::Middle);
    let status_label = gtk::Label::new(Some("正在按大小与 SHA-256 扫描重复文件…"));
    status_label.set_widget_name("jwm-files-dup-status");
    status_label.add_css_class("dim-label");
    header.append(&path_label);
    header.append(&status_label);
    root.append(&header);

    let kpi_row = gtk::Box::new(gtk::Orientation::Horizontal, 10);
    let (groups_card, groups_val) = kpi_card("重复文件组", "jwm-files-dup-groups");
    let (copies_card, copies_val) = kpi_card("多余副本数", "jwm-files-dup-copies");
    let (wasted_card, wasted_val) = kpi_card("可释放空间", "jwm-files-dup-wasted");
    kpi_row.append(&groups_card);
    kpi_row.append(&copies_card);
    kpi_row.append(&wasted_card);
    root.append(&kpi_row);

    let list_box = gtk::Box::new(gtk::Orientation::Vertical, 8);
    list_box.set_widget_name("jwm-files-dup-list");
    let scroll = gtk::ScrolledWindow::builder()
        .vexpand(true)
        .hexpand(true)
        .hscrollbar_policy(gtk::PolicyType::Never)
        .child(&list_box)
        .build();
    root.append(&scroll);

    let footer = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    let hint = gtk::Label::new(Some(
        "只读发现，不自动删除文件；不跟随符号链接且自动排除硬链接 · 按 Esc 关闭",
    ));
    hint.add_css_class("dim-label");
    hint.set_xalign(0.0);
    hint.set_hexpand(true);
    let close_btn = gtk::Button::with_label("关闭");
    close_btn.connect_clicked({
        let dialog = dialog.downgrade();
        move |_| {
            if let Some(dialog) = dialog.upgrade() {
                dialog.close();
            }
        }
    });
    footer.append(&hint);
    footer.append(&close_btn);
    root.append(&footer);

    dialog.set_child(Some(&root));

    let cancel = Cancellation::default();
    dialog.connect_destroy({
        let cancel = cancel.clone();
        move |_| cancel.cancel()
    });

    let keys = gtk::EventControllerKey::new();
    keys.set_propagation_phase(gtk::PropagationPhase::Capture);
    keys.connect_key_pressed({
        let dialog = dialog.downgrade();
        move |_, key, _, _| {
            if key == gdk::Key::Escape
                && let Some(dialog) = dialog.upgrade()
            {
                dialog.close();
                return glib::Propagation::Stop;
            }
            glib::Propagation::Proceed
        }
    });
    dialog.add_controller(keys);

    let (send, receive) = oneshot::channel();
    let scan_path = target_dir.clone();
    let scan_cancel = cancel.clone();
    let _ = thread::Builder::new()
        .name("jwm-files-dup-finder".into())
        .spawn(move || {
            let report = find_duplicates(&scan_path, root_identity, &scan_cancel);
            let _ = send.send(report);
        });

    let weak_dialog = dialog.downgrade();
    glib::MainContext::default().spawn_local(async move {
        let Ok(result) = receive.await else {
            return;
        };
        let Some(dialog) = weak_dialog.upgrade() else {
            return;
        };
        match result {
            Err(err) => status_label.set_text(&err),
            Ok(report) => {
                let mut note = format!("已扫描 {} 个文件", report.scanned_files);
                if report.truncated {
                    note.push_str("（部分项目因扫描边界、限制或文件变化未纳入）");
                }
                status_label.set_text(&note);
                groups_val.set_text(&report.groups.len().to_string());
                copies_val.set_text(&report.duplicate_copies().to_string());
                wasted_val.set_text(&format_bytes(report.total_wasted_bytes()));

                if report.groups.is_empty() {
                    let empty = gtk::Label::new(Some("未发现内容完全相同的重复文件。"));
                    empty.add_css_class("dim-label");
                    empty.set_margin_top(24);
                    list_box.append(&empty);
                    return;
                }

                for (idx, group) in report.groups.into_iter().take(60).enumerate() {
                    let card = gtk::Box::new(gtk::Orientation::Vertical, 6);
                    card.add_css_class("jwm-inspector-card");

                    let top = gtk::Box::new(gtk::Orientation::Horizontal, 8);
                    let short_sha: String = group.sha256_hex.chars().take(12).collect();
                    let title = gtk::Label::new(Some(&format!(
                        "组 #{} · {} 份相同 · 单份 {} · 可省 {}",
                        idx + 1,
                        group.paths.len(),
                        format_bytes(group.bytes),
                        format_bytes(group.wasted_bytes()),
                    )));
                    title.add_css_class("heading");
                    title.add_css_class("jwm-numeric");
                    title.set_xalign(0.0);
                    title.set_hexpand(true);
                    let sha_badge = gtk::Label::new(Some(&format!("SHA-256: {short_sha}…")));
                    sha_badge.add_css_class("jwm-disk-space");
                    sha_badge.set_tooltip_text(Some(&group.sha256_hex));
                    top.append(&title);
                    top.append(&sha_badge);
                    card.append(&top);

                    for path in group.paths {
                        let row = gtk::Box::new(gtk::Orientation::Horizontal, 6);
                        let rel = path
                            .strip_prefix(&target_dir)
                            .unwrap_or(&path)
                            .to_path_buf();
                        let lbl = gtk::Label::new(Some(&display_native_name(rel.as_os_str())));
                        lbl.set_xalign(0.0);
                        lbl.set_hexpand(true);
                        lbl.set_ellipsize(gtk::pango::EllipsizeMode::Middle);
                        lbl.set_selectable(true);
                        lbl.set_tooltip_text(Some(&display_native_name(path.as_os_str())));
                        row.append(&lbl);

                        let copy_btn = gtk::Button::from_icon_name("edit-copy-symbolic");
                        copy_btn.add_css_class("flat");
                        copy_btn.set_tooltip_text(Some("复制完整路径"));
                        let copy_path = display_native_name(path.as_os_str());
                        copy_btn.connect_clicked(move |btn| {
                            WidgetExt::display(btn).clipboard().set_text(&copy_path);
                        });
                        row.append(&copy_btn);

                        if let Some(parent_dir) = path.parent().map(Path::to_path_buf) {
                            let go_btn = gtk::Button::with_label("打开所在目录");
                            go_btn.add_css_class("flat");
                            let nav = navigate.clone();
                            let dlg = dialog.downgrade();
                            go_btn.connect_clicked(move |_| {
                                nav(parent_dir.clone());
                                if let Some(d) = dlg.upgrade() {
                                    d.close();
                                }
                            });
                            row.append(&go_btn);
                        }
                        card.append(&row);
                    }
                    list_box.append(&card);
                }
            }
        }
    });

    dialog.present();
    dialog
}

pub(super) fn install(
    app: &gtk::Application,
    window: &gtk::ApplicationWindow,
    state: &Shared,
    navigate: impl Fn(PathBuf) + 'static,
) {
    let action = gio::SimpleAction::new("find-duplicates", None);
    let weak_window = window.downgrade();
    let state = state.clone();
    let navigate: Rc<dyn Fn(PathBuf)> = Rc::new(navigate);
    let active = glib::WeakRef::<gtk::Window>::new();
    action.connect_activate(move |_, _| {
        if let Some(panel) = active.upgrade()
            && panel.is_visible()
        {
            panel.close();
        }
        let Some(window) = weak_window.upgrade() else {
            return;
        };
        let (dir, identity) = {
            let browser = state.borrow();
            if browser.in_knowledge()
                || browser.tabs.active().remote.is_some()
                || browser.pending.is_some()
            {
                return;
            }
            let Some(parent) = browser.parent.as_ref() else {
                return;
            };
            (browser.path().clone(), parent.identity())
        };
        let panel = show(&window, dir, identity, navigate.clone());
        active.set(Some(&panel));
    });
    window.add_action(&action);
    app.set_accels_for_action("win.find-duplicates", &["<Alt>d"]);
}

#[cfg(test)]
mod tests {
    use super::*;
    use jwm_file_core::{DirectoryHandle, file_sha256};
    use std::time::{SystemTime, UNIX_EPOCH};
    use std::{fs, os::unix::fs::symlink};

    #[test]
    fn finds_true_duplicates_and_ignores_hardlinks_symlinks_and_unique_content() {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir().join(format!("jwm-dup-test-{nonce}"));
        fs::create_dir_all(root.join("sub")).unwrap();
        let payload = vec![b'a'; SAMPLE_BYTES * 3];
        fs::write(root.join("a.txt"), &payload).unwrap();
        fs::write(root.join("sub/b.txt"), &payload).unwrap();
        // Equal size and head/tail samples do not establish a duplicate.
        let mut different = payload.clone();
        different[SAMPLE_BYTES + 1] = b'b';
        fs::write(root.join("c.txt"), different).unwrap();
        // Hardlink to a.txt -> same inode, must not be counted as duplicate copy.
        fs::hard_link(root.join("a.txt"), root.join("a_hardlink.txt")).unwrap();
        // Symlink to a.txt -> ignored.
        symlink(root.join("a.txt"), root.join("a_symlink.txt")).unwrap();

        let parent = DirectoryHandle::open(&root).unwrap();
        let cancel = Cancellation::default();
        let report = find_duplicates(&root, parent.identity(), &cancel).unwrap();
        let observed = fs::metadata(root.join("a.txt")).unwrap();
        use std::os::unix::fs::MetadataExt;
        let identity = FileIdentity {
            device: observed.dev(),
            inode: observed.ino(),
        };
        let expected = file_sha256(&root.join("a.txt"), identity, &cancel).unwrap();
        assert_eq!(report.groups[0].sha256_hex, expected.hex());
        assert!(!report.truncated);
        assert!(find_duplicates(&root, identity, &cancel).is_err());
        cancel.cancel();
        assert!(find_duplicates(&root, parent.identity(), &cancel).is_err());
        assert_eq!(report.groups.len(), 1);
        assert_eq!(report.groups[0].paths.len(), 2);
        assert_eq!(report.groups[0].bytes, payload.len() as u64);
        assert_eq!(report.total_wasted_bytes(), payload.len() as u64);

        let _ = fs::remove_dir_all(&root);
    }
}

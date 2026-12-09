//! Read-only duplicate file discovery by size, head/tail sample, and verified SHA-256 (Alt+D).
use crate::{Shared, browser_chrome, transfer_progress::format_bytes};
use futures_channel::oneshot;
use gtk4::{self as gtk, gdk, gio, glib, prelude::*};
use jwm_file_core::{Cancellation, FileIdentity, display_native_name, file_sha256};
use std::{
    collections::{HashMap, HashSet},
    fs::{self, File},
    io::{Read, Seek, SeekFrom},
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
    rc::Rc,
    thread,
};

const TITLE: &str = "JWM Files · 重复文件发现（只读）";
const MAX_SCAN_FILES: usize = 100_000;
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

fn quick_fingerprint(path: &Path, size: u64) -> Option<u64> {
    let mut file = File::open(path).ok()?;
    let mut buf = [0u8; SAMPLE_BYTES];
    let mut hash = 0xcbf29ce484222325u64;
    let head = file.read(&mut buf).ok()?;
    hash = fnv1a_update(hash, &buf[..head]);
    if size > SAMPLE_BYTES as u64 {
        let tail_offset = size.saturating_sub(SAMPLE_BYTES as u64);
        if file.seek(SeekFrom::Start(tail_offset)).is_ok() {
            let tail = file.read(&mut buf).ok()?;
            hash = fnv1a_update(hash, &buf[..tail]);
        }
    }
    Some(hash)
}

/// Pure read-only 3-stage duplicate discovery: exact size -> head/tail fingerprint -> verified SHA-256.
/// Never follows symlinks, stays on the same mount, and deduplicates hardlinks by (dev, ino).
pub(crate) fn find_duplicates(
    root: &Path,
    cancel: &Cancellation,
) -> Result<DuplicateReport, String> {
    let root_meta = fs::symlink_metadata(root).map_err(|e| format!("无法读取目录：{e}"))?;
    if !root_meta.is_dir() {
        return Err("目标不是目录。".into());
    }
    let root_dev = root_meta.dev();
    let mut by_size: HashMap<u64, Vec<(PathBuf, FileIdentity)>> = HashMap::new();
    let mut seen_inodes: HashSet<(u64, u64)> = HashSet::new();
    let mut stack = vec![root.to_path_buf()];
    let mut scanned_files = 0usize;
    let mut truncated = false;

    while let Some(dir) = stack.pop() {
        if cancel.check().is_err() {
            return Err("扫描已取消。".into());
        }
        let Ok(entries) = fs::read_dir(&dir) else {
            continue;
        };
        for entry_res in entries {
            if cancel.check().is_err() {
                return Err("扫描已取消。".into());
            }
            if scanned_files >= MAX_SCAN_FILES {
                truncated = true;
                break;
            }
            let Ok(entry) = entry_res else { continue };
            let path = entry.path();
            let Ok(meta) = fs::symlink_metadata(&path) else {
                continue;
            };
            if meta.file_type().is_symlink() {
                continue;
            }
            if meta.is_dir() {
                if meta.dev() == root_dev {
                    stack.push(path);
                }
            } else if meta.is_file() {
                scanned_files += 1;
                let size = meta.len();
                if size == 0 {
                    continue;
                }
                let id = FileIdentity {
                    device: meta.dev(),
                    inode: meta.ino(),
                };
                if !seen_inodes.insert((id.device, id.inode)) {
                    continue;
                }
                by_size.entry(size).or_default().push((path, id));
            }
        }
        if truncated {
            break;
        }
    }

    // Stage 2 & 3: sample hash then full verified SHA-256 only on colliding buckets.
    let mut groups = Vec::new();
    for (size, candidates) in by_size {
        if candidates.len() < 2 {
            continue;
        }
        if cancel.check().is_err() {
            return Err("扫描已取消。".into());
        }
        let mut by_sample: HashMap<u64, Vec<(PathBuf, FileIdentity)>> = HashMap::new();
        for (path, id) in candidates {
            if let Some(fp) = quick_fingerprint(&path, size) {
                by_sample.entry(fp).or_default().push((path, id));
            }
        }
        for (_, sample_bucket) in by_sample {
            if sample_bucket.len() < 2 {
                continue;
            }
            let mut by_sha: HashMap<String, Vec<PathBuf>> = HashMap::new();
            for (path, id) in sample_bucket {
                if cancel.check().is_err() {
                    return Err("扫描已取消。".into());
                }
                if let Ok(digest) = file_sha256(&path, id, cancel) {
                    by_sha.entry(digest.hex()).or_default().push(path);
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
            let report = find_duplicates(&scan_path, &scan_cancel);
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
                    note.push_str("（已达 10 万项上限）");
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
        let dir = {
            let browser = state.borrow();
            if browser.in_knowledge() || browser.tabs.active().remote.is_some() {
                return;
            }
            browser.path().clone()
        };
        let panel = show(&window, dir, navigate.clone());
        active.set(Some(&panel));
    });
    window.add_action(&action);
    app.set_accels_for_action("win.find-duplicates", &["<Alt>d"]);
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;
    use std::time::{SystemTime, UNIX_EPOCH};

    #[test]
    fn finds_true_duplicates_and_ignores_hardlinks_symlinks_and_unique_content() {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir().join(format!("jwm-dup-test-{nonce}"));
        fs::create_dir_all(root.join("sub")).unwrap();
        let payload = b"identical-duplicate-content-1234567890";
        fs::write(root.join("a.txt"), payload).unwrap();
        fs::write(root.join("sub/b.txt"), payload).unwrap();
        // Same size, different content -> not a duplicate.
        fs::write(
            root.join("c.txt"),
            b"different-duplicate-content-1234567890",
        )
        .unwrap();
        // Hardlink to a.txt -> same inode, must not be counted as duplicate copy.
        fs::hard_link(root.join("a.txt"), root.join("a_hardlink.txt")).unwrap();
        // Symlink to a.txt -> ignored.
        symlink(root.join("a.txt"), root.join("a_symlink.txt")).unwrap();

        let report = find_duplicates(&root, &Cancellation::default()).unwrap();
        assert_eq!(report.groups.len(), 1);
        assert_eq!(report.groups[0].paths.len(), 2);
        assert_eq!(report.groups[0].bytes, payload.len() as u64);
        assert_eq!(report.total_wasted_bytes(), payload.len() as u64);

        let _ = fs::remove_dir_all(&root);
    }
}

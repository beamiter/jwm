//! Interactive directory space analyzer by item size and file category (Alt+U).
use crate::{Shared, browser_chrome, transfer_progress::format_bytes};
use futures_channel::oneshot;
use gtk4::{self as gtk, gdk, gio, glib, prelude::*};
use jwm_file_core::{Cancellation, display_native_name};
use std::{
    collections::HashSet,
    ffi::OsStr,
    fs,
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
    rc::Rc,
    thread,
};

const TITLE: &str = "JWM Files · 空间分析";
const MAX_VISITED_ENTRIES: usize = 250_000;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum SpaceCategory {
    Images,
    Media,
    Documents,
    Code,
    Archives,
    Other,
}

impl SpaceCategory {
    const ALL: [Self; 6] = [
        Self::Images,
        Self::Media,
        Self::Documents,
        Self::Code,
        Self::Archives,
        Self::Other,
    ];

    fn index(self) -> usize {
        match self {
            Self::Images => 0,
            Self::Media => 1,
            Self::Documents => 2,
            Self::Code => 3,
            Self::Archives => 4,
            Self::Other => 5,
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::Images => "图片",
            Self::Media => "音视频",
            Self::Documents => "文档",
            Self::Code => "代码",
            Self::Archives => "压缩包",
            Self::Other => "其他",
        }
    }

    fn css_class(self) -> &'static str {
        match self {
            Self::Images => "jwm-space-cat-images",
            Self::Media => "jwm-space-cat-media",
            Self::Documents => "jwm-space-cat-documents",
            Self::Code => "jwm-space-cat-code",
            Self::Archives => "jwm-space-cat-archives",
            Self::Other => "jwm-space-cat-other",
        }
    }

    pub(crate) fn classify(path: &Path) -> Self {
        let ext = path
            .extension()
            .and_then(OsStr::to_str)
            .unwrap_or_default()
            .to_ascii_lowercase();
        match ext.as_str() {
            "png" | "jpg" | "jpeg" | "gif" | "webp" | "avif" | "heic" | "svg" | "bmp" | "tif"
            | "tiff" => Self::Images,
            "mp3" | "flac" | "aac" | "m4a" | "wav" | "ogg" | "opus" | "mp4" | "mkv" | "mov"
            | "webm" | "avi" | "m4v" | "mpeg" => Self::Media,
            "pdf" | "md" | "markdown" | "txt" | "rtf" | "doc" | "docx" | "odt" | "epub" | "csv"
            | "tsv" | "xls" | "xlsx" | "ods" | "ppt" | "pptx" | "odp" => Self::Documents,
            "rs" | "py" | "go" | "sh" | "bash" | "zsh" | "c" | "h" | "cpp" | "hpp" | "js"
            | "jsx" | "ts" | "tsx" | "java" | "kt" | "swift" | "css" | "scss" | "html" | "xml"
            | "json" | "toml" | "yaml" | "yml" | "sql" | "lua" | "rb" => Self::Code,
            "zip" | "7z" | "rar" | "tar" | "tgz" | "gz" | "bz2" | "tbz" | "tbz2" | "xz" | "txz"
            | "zst" => Self::Archives,
            _ => Self::Other,
        }
    }
}

#[derive(Clone, Debug)]
pub(crate) struct ChildUsage {
    pub(crate) name: String,
    pub(crate) path: PathBuf,
    pub(crate) is_dir: bool,
    pub(crate) bytes: u64,
    pub(crate) files: u64,
}

#[derive(Clone, Debug)]
pub(crate) struct SpaceReport {
    pub(crate) total_bytes: u64,
    pub(crate) total_files: u64,
    pub(crate) total_dirs: u64,
    pub(crate) skipped: u64,
    pub(crate) truncated: bool,
    pub(crate) categories: [u64; 6],
    pub(crate) children: Vec<ChildUsage>,
}

/// Same-mount, symlink-safe recursive space scan with hardlink deduplication.
pub(crate) fn analyze_directory(root: &Path, cancel: &Cancellation) -> Result<SpaceReport, String> {
    let root_meta = fs::symlink_metadata(root).map_err(|e| format!("无法读取目录：{e}"))?;
    if !root_meta.is_dir() {
        return Err("目标不是目录。".into());
    }
    let root_dev = root_meta.dev();
    let mut seen_inodes: HashSet<(u64, u64)> = HashSet::new();
    let mut categories = [0u64; 6];
    let mut total_bytes = 0u64;
    let mut total_files = 0u64;
    let mut total_dirs = 0u64;
    let mut skipped = 0u64;
    let mut visited = 0usize;
    let mut truncated = false;
    let mut children = Vec::new();

    let top_entries = fs::read_dir(root).map_err(|e| format!("无法列出目录：{e}"))?;
    for entry_res in top_entries {
        if cancel.check().is_err() {
            return Err("分析已取消。".into());
        }
        let Ok(entry) = entry_res else {
            skipped += 1;
            continue;
        };
        let child_path = entry.path();
        let Ok(meta) = fs::symlink_metadata(&child_path) else {
            skipped += 1;
            continue;
        };
        let display_name = display_native_name(entry.file_name().as_os_str());
        if meta.file_type().is_symlink() {
            continue;
        }
        if meta.is_file() {
            let key = (meta.dev(), meta.ino());
            let bytes = if meta.nlink() > 1 && !seen_inodes.insert(key) {
                0
            } else {
                meta.len()
            };
            let cat = SpaceCategory::classify(&child_path);
            categories[cat.index()] = categories[cat.index()].saturating_add(bytes);
            total_bytes = total_bytes.saturating_add(bytes);
            total_files += 1;
            visited += 1;
            children.push(ChildUsage {
                name: display_name,
                path: child_path,
                is_dir: false,
                bytes,
                files: 1,
            });
        } else if meta.is_dir() {
            total_dirs += 1;
            if meta.dev() != root_dev {
                children.push(ChildUsage {
                    name: display_name,
                    path: child_path,
                    is_dir: true,
                    bytes: 0,
                    files: 0,
                });
                continue;
            }
            let mut sub_bytes = 0u64;
            let mut sub_files = 0u64;
            let mut stack = vec![child_path.clone()];
            while let Some(dir) = stack.pop() {
                if cancel.check().is_err() {
                    return Err("分析已取消。".into());
                }
                if visited >= MAX_VISITED_ENTRIES {
                    truncated = true;
                    break;
                }
                let Ok(read) = fs::read_dir(&dir) else {
                    skipped += 1;
                    continue;
                };
                for sub_res in read {
                    if visited >= MAX_VISITED_ENTRIES {
                        truncated = true;
                        break;
                    }
                    visited += 1;
                    let Ok(sub_entry) = sub_res else {
                        skipped += 1;
                        continue;
                    };
                    let p = sub_entry.path();
                    let Ok(m) = fs::symlink_metadata(&p) else {
                        skipped += 1;
                        continue;
                    };
                    if m.file_type().is_symlink() {
                        continue;
                    }
                    if m.is_dir() {
                        total_dirs += 1;
                        if m.dev() == root_dev {
                            stack.push(p);
                        }
                    } else if m.is_file() {
                        let key = (m.dev(), m.ino());
                        let bytes = if m.nlink() > 1 && !seen_inodes.insert(key) {
                            0
                        } else {
                            m.len()
                        };
                        let cat = SpaceCategory::classify(&p);
                        categories[cat.index()] = categories[cat.index()].saturating_add(bytes);
                        sub_bytes = sub_bytes.saturating_add(bytes);
                        sub_files += 1;
                    }
                }
            }
            total_bytes = total_bytes.saturating_add(sub_bytes);
            total_files = total_files.saturating_add(sub_files);
            children.push(ChildUsage {
                name: display_name,
                path: child_path,
                is_dir: true,
                bytes: sub_bytes,
                files: sub_files,
            });
        }
    }

    children.sort_by(|a, b| b.bytes.cmp(&a.bytes).then_with(|| a.name.cmp(&b.name)));
    Ok(SpaceReport {
        total_bytes,
        total_files,
        total_dirs,
        skipped,
        truncated,
        categories,
        children,
    })
}

fn kpi_card(title: &str, value_widget_name: &str) -> (gtk::Box, gtk::Label) {
    let card = gtk::Box::new(gtk::Orientation::Vertical, 2);
    card.add_css_class("jwm-inspector-card");
    card.set_hexpand(true);
    let label = gtk::Label::new(Some(title));
    label.add_css_class("jwm-inspector-key");
    label.set_xalign(0.0);
    let value = gtk::Label::new(Some("—"));
    value.set_widget_name(value_widget_name);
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
        .default_width(720)
        .default_height(540)
        .build();
    dialog.set_application(parent.application().as_ref());
    browser_chrome::style(&dialog);
    dialog.add_css_class("jwm-space-analyzer");
    dialog.set_widget_name("jwm-files-space-analyzer");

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
    path_label.set_selectable(true);
    let status_label = gtk::Label::new(Some("正在扫描目录占用…"));
    status_label.set_widget_name("jwm-files-space-status");
    status_label.add_css_class("dim-label");
    header.append(&path_label);
    header.append(&status_label);
    root.append(&header);

    // KPI Cards
    let kpi_row = gtk::Box::new(gtk::Orientation::Horizontal, 10);
    let (total_card, total_val) = kpi_card("总占用空间", "jwm-files-space-total");
    let (files_card, files_val) = kpi_card("文件总数", "jwm-files-space-files");
    let (dirs_card, dirs_val) = kpi_card("子文件夹", "jwm-files-space-dirs");
    kpi_row.append(&total_card);
    kpi_row.append(&files_card);
    kpi_row.append(&dirs_card);
    root.append(&kpi_row);

    // Category distribution section
    let cat_card = gtk::Box::new(gtk::Orientation::Vertical, 8);
    cat_card.add_css_class("jwm-inspector-card");
    let cat_heading = gtk::Label::new(Some("按文件类型分布"));
    cat_heading.add_css_class("heading");
    cat_heading.set_xalign(0.0);
    cat_card.append(&cat_heading);
    let stacked_bar = gtk::Box::new(gtk::Orientation::Horizontal, 2);
    stacked_bar.add_css_class("jwm-space-stacked-bar");
    stacked_bar.set_height_request(14);
    cat_card.append(&stacked_bar);
    let cat_legend = gtk::Box::new(gtk::Orientation::Horizontal, 10);
    cat_legend.set_widget_name("jwm-files-space-categories");
    cat_card.append(&cat_legend);
    root.append(&cat_card);

    // Top children ranked list
    let list_heading = gtk::Label::new(Some("目录占用排行（按大小降序）"));
    list_heading.add_css_class("heading");
    list_heading.set_xalign(0.0);
    root.append(&list_heading);

    let list_box = gtk::Box::new(gtk::Orientation::Vertical, 6);
    list_box.set_widget_name("jwm-files-space-items");
    let scroll = gtk::ScrolledWindow::builder()
        .vexpand(true)
        .hexpand(true)
        .hscrollbar_policy(gtk::PolicyType::Never)
        .child(&list_box)
        .build();
    root.append(&scroll);

    let footer = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    let hint = gtk::Label::new(Some(
        "同挂载点统计，不跟随符号链接，自动去重硬链接 · 按 Esc 关闭",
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
        .name("jwm-files-space-analyzer".into())
        .spawn(move || {
            let report = analyze_directory(&scan_path, &scan_cancel);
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
            Err(err) => {
                status_label.set_text(&err);
            }
            Ok(report) => {
                let mut note = format!("已扫描 {} 项", report.children.len());
                if report.truncated {
                    note.push_str("（已达 25 万项上限）");
                }
                if report.skipped > 0 {
                    note.push_str(&format!(" · 跳过 {} 项", report.skipped));
                }
                status_label.set_text(&note);
                total_val.set_text(&format_bytes(report.total_bytes));
                files_val.set_text(&report.total_files.to_string());
                dirs_val.set_text(&report.total_dirs.to_string());

                // Render stacked category bar & legend
                let denom = report.total_bytes.max(1) as f64;
                for cat in SpaceCategory::ALL {
                    let bytes = report.categories[cat.index()];
                    if bytes == 0 {
                        continue;
                    }
                    let pct = (bytes as f64 / denom) * 100.0;
                    let seg = gtk::Box::new(gtk::Orientation::Horizontal, 0);
                    seg.add_css_class("jwm-space-segment");
                    seg.add_css_class(cat.css_class());
                    seg.set_hexpand(true);
                    let weight = ((pct.round() as i32).max(2)) * 3;
                    seg.set_width_request(weight.min(240));
                    seg.set_tooltip_text(Some(&format!(
                        "{}：{}（{:.1}%）",
                        cat.label(),
                        format_bytes(bytes),
                        pct
                    )));
                    stacked_bar.append(&seg);

                    let item = gtk::Box::new(gtk::Orientation::Horizontal, 4);
                    let dot = gtk::Label::new(Some("●"));
                    dot.add_css_class("jwm-tag-dot");
                    dot.add_css_class(cat.css_class());
                    let text = gtk::Label::new(Some(&format!(
                        "{} {} ({:.0}%)",
                        cat.label(),
                        format_bytes(bytes),
                        pct
                    )));
                    text.add_css_class("dim-label");
                    text.add_css_class("jwm-numeric");
                    item.append(&dot);
                    item.append(&text);
                    cat_legend.append(&item);
                }

                // Render top 80 children ranked by size
                if report.children.is_empty() {
                    let empty = gtk::Label::new(Some("此目录为空"));
                    empty.add_css_class("dim-label");
                    list_box.append(&empty);
                }
                for child in report.children.into_iter().take(80) {
                    let row = gtk::Box::new(gtk::Orientation::Horizontal, 10);
                    row.add_css_class("jwm-space-row");

                    let icon_name = if child.is_dir {
                        "folder-symbolic"
                    } else {
                        "text-x-generic-symbolic"
                    };
                    let icon = gtk::Image::from_icon_name(icon_name);
                    icon.set_pixel_size(18);
                    row.append(&icon);

                    let mid = gtk::Box::new(gtk::Orientation::Vertical, 3);
                    mid.set_hexpand(true);
                    let top_line = gtk::Box::new(gtk::Orientation::Horizontal, 8);
                    let name_lbl = gtk::Label::new(Some(&child.name));
                    name_lbl.set_xalign(0.0);
                    name_lbl.set_hexpand(true);
                    name_lbl.set_ellipsize(gtk::pango::EllipsizeMode::Middle);
                    let pct = if report.total_bytes == 0 {
                        0.0
                    } else {
                        (child.bytes as f64 / report.total_bytes as f64) * 100.0
                    };
                    let stat_text = if child.is_dir {
                        format!(
                            "{} · {:.1}% · {} 个文件",
                            format_bytes(child.bytes),
                            pct,
                            child.files
                        )
                    } else {
                        format!("{} · {:.1}%", format_bytes(child.bytes), pct)
                    };
                    let stat_lbl = gtk::Label::new(Some(&stat_text));
                    stat_lbl.add_css_class("dim-label");
                    stat_lbl.add_css_class("jwm-numeric");
                    top_line.append(&name_lbl);
                    top_line.append(&stat_lbl);
                    mid.append(&top_line);

                    let bar = gtk::ProgressBar::new();
                    bar.add_css_class("jwm-space-bar");
                    bar.set_fraction((pct / 100.0).clamp(0.0, 1.0));
                    mid.append(&bar);
                    row.append(&mid);

                    if child.is_dir {
                        let open_btn = gtk::Button::with_label("进入");
                        open_btn.add_css_class("flat");
                        open_btn.set_valign(gtk::Align::Center);
                        let nav = navigate.clone();
                        let dest = child.path.clone();
                        let dlg = dialog.downgrade();
                        open_btn.connect_clicked(move |_| {
                            nav(dest.clone());
                            if let Some(d) = dlg.upgrade() {
                                d.close();
                            }
                        });
                        row.append(&open_btn);
                    }
                    list_box.append(&row);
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
    let action = gio::SimpleAction::new("space-analyzer", None);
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
    app.set_accels_for_action("win.space-analyzer", &["<Alt>u"]);
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;
    use std::time::{SystemTime, UNIX_EPOCH};

    #[test]
    fn analyzes_sizes_categories_ignores_symlinks_and_dedups_hardlinks() {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir().join(format!("jwm-space-test-{nonce}"));
        fs::create_dir_all(root.join("sub")).unwrap();
        fs::write(root.join("code.rs"), vec![b'a'; 100]).unwrap();
        fs::write(root.join("sub/pic.png"), vec![b'b'; 300]).unwrap();
        fs::hard_link(root.join("sub/pic.png"), root.join("sub/pic_link.png")).unwrap();
        symlink(root.join("sub/pic.png"), root.join("sym.png")).unwrap();

        let report = analyze_directory(&root, &Cancellation::default()).unwrap();
        assert_eq!(report.total_bytes, 400);
        assert_eq!(report.total_files, 3);
        assert_eq!(report.total_dirs, 1);
        assert_eq!(report.categories[SpaceCategory::Images.index()], 300);
        assert_eq!(report.categories[SpaceCategory::Code.index()], 100);
        assert_eq!(report.children[0].name, "sub");
        assert_eq!(report.children[0].bytes, 300);
        assert_eq!(report.children[1].name, "code.rs");
        assert_eq!(report.children[1].bytes, 100);

        let _ = fs::remove_dir_all(&root);
    }
}

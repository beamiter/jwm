//! Interactive, read-only accounting of regular-file sizes by direct child.
//! All I/O runs through the descriptor-anchored directory usage visitor.
use crate::{
    IndexedReveal,
    row_model::FileIcon,
    storage_tools::{
        Language, Panel, Progress, ProgressSlot, Root, Summary, icon_button, single_line,
    },
};
use gtk4::{self as gtk, prelude::*};
use jwm_content_ui::{accessibility, forms, results::ResultList};
use jwm_file_core::{
    Cancellation, DirectoryUsageError, FileIdentity, FileKind, UsageBytes, display_contains,
    display_native_name, visit_directory_usage,
};
use std::{
    cell::Cell,
    collections::HashMap,
    ffi::{OsStr, OsString},
    path::Path,
    rc::Rc,
    sync::Arc,
};

const MAX_VISITED_ENTRIES: u64 = 250_000;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum SpaceCategory {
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

    fn label(self, language: Language) -> &'static str {
        match self {
            Self::Images => language.text("图片", "Images"),
            Self::Media => language.text("音视频", "Media"),
            Self::Documents => language.text("文档", "Documents"),
            Self::Code => language.text("代码", "Code"),
            Self::Archives => language.text("压缩包", "Archives"),
            Self::Other => language.text("其他", "Other"),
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

    fn classify(path: &Path) -> Self {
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

#[derive(Clone, Copy, Default, Debug)]
struct Bucket {
    bytes: UsageBytes,
    files: u64,
}

impl Bucket {
    fn add(&mut self, bytes: UsageBytes) {
        self.bytes.logical += bytes.logical;
        self.bytes.allocated += bytes.allocated;
        self.files += 1;
    }
}

enum Detail {
    Directory(Box<[Bucket; 6]>),
    File(SpaceCategory),
}

struct Child {
    name: OsString,
    identity: FileIdentity,
    total: Bucket,
    detail: Detail,
}

impl Child {
    fn bucket(&self, category: Option<SpaceCategory>) -> Bucket {
        match (category, &self.detail) {
            (Some(cat), Detail::Directory(categories)) => categories[cat.index()],
            (Some(cat), Detail::File(file)) if cat != *file => Bucket::default(),
            _ => self.total,
        }
    }

    fn location(&self, root: &Root) -> IndexedReveal {
        IndexedReveal {
            root: root.path.clone(),
            root_identity: root.identity,
            parent: root.identity,
            relative: self.name.clone().into(),
            item: self.identity,
            kind: match self.detail {
                Detail::Directory(_) => FileKind::Directory,
                Detail::File(_) => FileKind::Regular,
            },
        }
    }
}

pub(super) struct SpaceReport {
    pub summary: Summary,
    root: Root,
    total: Bucket,
    dirs: u64,
    categories: [Bucket; 6],
    children: Vec<Child>,
}

pub(super) fn analyze_directory(
    root: Root,
    cancel: &Cancellation,
    progress: &ProgressSlot,
) -> Result<SpaceReport, DirectoryUsageError> {
    let mut directories = HashMap::<OsString, usize>::new();
    let mut children = Vec::new();
    let mut categories = [Bucket::default(); 6];
    let mut observed = 0usize;
    let summary = visit_directory_usage(
        &root.path,
        root.identity,
        cancel,
        MAX_VISITED_ENTRIES,
        |entry| {
            observed += 1;
            if observed.is_multiple_of(128) {
                Progress::Entries(observed).publish(progress);
            }
            let top = entry.parent.components().next();
            let Some(bytes) = entry.file else {
                if top.is_none() {
                    directories.insert(entry.name.to_owned(), children.len());
                    children.push(Child {
                        name: entry.name.to_owned(),
                        identity: entry.identity,
                        total: Bucket::default(),
                        detail: Detail::Directory(Box::default()),
                    });
                }
                return;
            };
            let category = SpaceCategory::classify(Path::new(entry.name));
            categories[category.index()].add(bytes);
            if let Some(top) = top {
                // A directory is reported before any of its descendants.
                if let Some(index) = directories.get(top.as_os_str()) {
                    let child = &mut children[*index];
                    child.total.add(bytes);
                    if let Detail::Directory(types) = &mut child.detail {
                        types[category.index()].add(bytes);
                    }
                }
            } else {
                children.push(Child {
                    name: entry.name.to_owned(),
                    identity: entry.identity,
                    total: Bucket { bytes, files: 1 },
                    detail: Detail::File(category),
                });
            }
        },
    )?;
    Ok(SpaceReport {
        root,
        total: Bucket {
            bytes: UsageBytes {
                logical: summary.logical_bytes,
                allocated: summary.allocated_bytes,
            },
            files: summary.files,
        },
        dirs: summary.directories,
        categories,
        children,
        summary: Summary {
            observed: summary.files + summary.directories + summary.symlinks + summary.other,
            skipped: summary.skipped,
            excluded_mounts: summary.excluded_mounts,
            incomplete: summary.incomplete,
            limited: summary.limit_reached,
        },
    })
}

#[derive(Clone, Copy, Default)]
pub(super) struct Mode {
    logical: bool,
    category: Option<SpaceCategory>,
}

impl Mode {
    fn bytes(self, bucket: Bucket) -> u64 {
        if self.logical {
            bucket.bytes.logical
        } else {
            bucket.bytes.allocated
        }
    }
    fn total(self, report: &SpaceReport) -> u64 {
        self.bytes(
            self.category
                .map_or(report.total, |cat| report.categories[cat.index()]),
        )
    }
}

impl SpaceReport {
    fn ranked(&self, mode: Mode, query: &str, cancel: &Cancellation) -> Vec<u32> {
        let mut keys = Vec::new();
        for (i, child) in self.children.iter().enumerate() {
            if cancel.check().is_err() {
                return Vec::new();
            }
            if mode.category.is_some() && child.bucket(mode.category).files == 0 {
                continue;
            }
            if query.is_empty()
                || display_contains(&display_native_name(&child.name).to_lowercase(), query)
            {
                keys.push(i as u32);
            }
        }
        let child = |i: u32| &self.children[i as usize];
        let size = |i| mode.bytes(child(i).bucket(mode.category));
        keys.sort_unstable_by(|&a, &b| {
            size(b)
                .cmp(&size(a))
                .then_with(|| child(a).name.cmp(&child(b).name))
        });
        keys
    }
}

fn fraction(bytes: u64, total: u64) -> f64 {
    bytes as f64 / total.max(1) as f64
}

fn percentage(bytes: u64, total: u64) -> String {
    let pct = fraction(bytes, total) * 100.;
    if bytes != 0 && pct < 0.1 {
        "<0.1%".into()
    } else {
        format!("{pct:.1}%")
    }
}

/// Cumulative edges keep the graph proportional at every window width.
/// A positive category can be smaller than one pixel, so the adjacent
/// legend always includes its exact quantity and a textual percentage.
fn edges(weights: [u64; 6], width: i32) -> [i32; 6] {
    let total = weights.iter().sum();
    let mut sum = 0;
    weights.map(|bytes| {
        sum += bytes;
        (fraction(sum, total) * f64::from(width)).round() as i32
    })
}

fn distribution(
    panel: &Panel,
    report: &SpaceReport,
    mode: Mode,
    chart: &gtk::DrawingArea,
    labels: &[gtk::Label; 6],
) {
    let values = report.categories.map(|b| mode.bytes(b));
    let total = mode.bytes(report.total);
    let mut description = Vec::new();
    for category in SpaceCategory::ALL {
        let index = category.index();
        let label = &labels[index];
        let value = values[index];
        let quantity = format!(
            "{} · {}",
            panel.lang.size_text(value),
            percentage(value, total)
        );
        let full = format!("{}  {quantity}", category.label(panel.lang));
        label.set_label(&full);
        label.set_tooltip_text(Some(&full));
        description.push(full);
    }
    accessibility::set_text(
        chart,
        panel.lang.text("各文件类型占比", "Size by file type"),
        Some(&description.join(", ")),
    );
    let labels = labels.clone();
    chart.set_draw_func(move |area, context, width, height| {
        let mut start = 0;
        for (i, end) in edges(values, width).into_iter().enumerate() {
            let Some(dot) = labels[i].prev_sibling() else {
                continue;
            };
            let color = dot.style_context().color();
            context.set_source_rgba(
                color.red() as f64,
                color.green() as f64,
                color.blue() as f64,
                color.alpha() as f64,
            );
            let x = if area.direction() == gtk::TextDirection::Rtl {
                width - end
            } else {
                start
            };
            context.rectangle(x as f64, 0., (end - start) as f64, height as f64);
            let _ = context.fill();
            start = end;
        }
    });
}

fn space_row(
    report: Arc<SpaceReport>,
    current: Rc<Cell<Mode>>,
    lang: Language,
) -> (gtk::Box, impl Fn(u32)) {
    let row = gtk::Box::new(gtk::Orientation::Horizontal, 10);
    row.add_css_class("jwm-space-row");
    let icon = gtk::Image::new();
    icon.set_pixel_size(20);
    row.append(&icon);
    let content = gtk::Box::new(gtk::Orientation::Vertical, 4);
    let top = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    let name = single_line();
    let stat = gtk::Label::new(None);
    stat.add_css_class("jwm-numeric");
    let bar = gtk::ProgressBar::new();
    bar.add_css_class("jwm-space-bar");
    top.append(&name);
    top.append(&stat);
    content.append(&top);
    content.append(&bar);
    row.append(&content);
    (row, move |key| {
        let mode = current.get();
        let child = &report.children[key as usize];
        let bucket = child.bucket(mode.category);
        let bytes = mode.bytes(bucket);
        let total = mode.total(&report);
        let kind = if matches!(child.detail, Detail::Directory(_)) {
            FileKind::Directory
        } else {
            FileKind::Regular
        };
        FileIcon::for_entry(kind, &child.name).apply(&icon);
        let label = display_native_name(&child.name);
        name.set_text(&label);
        name.set_tooltip_text(Some(&label));
        let size = format!("{} · {}", lang.size_text(bytes), percentage(bytes, total));
        let text = if kind == FileKind::Directory {
            match lang {
                Language::Chinese => format!("{} 个文件 · {size}", bucket.files),
                Language::English if bucket.files == 1 => format!("1 file · {size}"),
                Language::English => format!("{} files · {size}", bucket.files),
            }
        } else {
            size
        };
        stat.set_text(&text);
        bar.set_fraction(fraction(bytes, total));
    })
}

pub(super) fn present(panel: &Rc<Panel>, data: SpaceReport) {
    let report = Arc::new(data);
    let lang = panel.lang;
    for (label, text) in panel.metrics.iter().zip([
        lang.size_text(report.total.bytes.logical),
        lang.size_text(report.total.bytes.allocated),
        report.total.files.to_string(),
    ]) {
        label.set_label(&text);
    }

    let chart = gtk::DrawingArea::new();
    chart.add_css_class("jwm-space-stacked-bar");
    chart.set_content_height(12);
    chart.set_widget_name("jwm-space-graph");
    panel.body.append(&chart);
    // Let long translations and large text reflow as a whole. Ellipsizing
    // a category in the middle can hide its quantity on narrow windows.
    let legend = gtk::FlowBox::builder()
        .selection_mode(gtk::SelectionMode::None)
        .focusable(false)
        .homogeneous(true)
        .min_children_per_line(1)
        .max_children_per_line(3)
        .column_spacing(8)
        .row_spacing(4)
        .build();
    legend.set_widget_name("jwm-files-space-categories");
    let labels = SpaceCategory::ALL.map(|category| {
        let item = gtk::Box::new(gtk::Orientation::Horizontal, 4);
        let dot = gtk::Label::new(Some("●"));
        dot.add_css_class("jwm-tag-dot");
        dot.add_css_class(category.css_class());
        let label = gtk::Label::builder().xalign(0.0).hexpand(true).build();
        label.add_css_class("jwm-numeric");
        item.append(&dot);
        item.append(&label);
        let cell = gtk::FlowBoxChild::builder()
            .child(&item)
            .focusable(false)
            .build();
        legend.insert(&cell, -1);
        label
    });
    panel.body.append(&legend);

    let toolbar = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    let mut kinds = vec![lang.text("全部类型", "All types")];
    kinds.extend(SpaceCategory::ALL.map(|cat| cat.label(lang)));
    let mode = Rc::new(Cell::new(panel.mode.get()));
    let select = gtk::DropDown::from_strings(&kinds);
    select.set_selected(mode.get().category.map_or(0, |cat| cat.index() as u32 + 1));
    accessibility::set_text(
        &select,
        lang.text("按文件类型筛选", "Filter by file type"),
        None,
    );
    select.set_widget_name("jwm-storage-category");
    toolbar.append(&select);
    let folders = single_line();
    folders.set_widget_name("jwm-files-space-dirs");
    folders.set_text(&match lang {
        Language::Chinese => format!("{} 个文件夹", report.dirs),
        Language::English if report.dirs == 1 => "1 folder".into(),
        Language::English => format!("{} folders", report.dirs),
    });
    toolbar.append(&folders);
    let physical = gtk::ToggleButton::with_label(lang.text("磁盘占用", "On disk"));
    physical.set_widget_name("jwm-storage-physical");
    let logical = gtk::ToggleButton::with_label(lang.text("文件大小", "File size"));
    logical.set_widget_name("jwm-storage-logical");
    toolbar.append(&forms::segments(&[&physical, &logical]));
    if mode.get().logical {
        logical.set_active(true);
    } else {
        physical.set_active(true);
    }
    let enter = icon_button(
        "go-next-symbolic",
        lang.text("分析所选文件夹 (Enter)", "Analyse selected folder (Enter)"),
    );
    enter.set_widget_name("jwm-storage-enter");
    enter.set_sensitive(false);
    toolbar.append(&enter);
    panel.body.append(&toolbar);

    let list = ResultList::new(lang.text("按所选大小排序", "Items by size"), {
        let report = report.clone();
        let mode = mode.clone();
        move || space_row(report.clone(), mode.clone(), lang)
    });
    list.view.set_widget_name("jwm-files-space-items");
    list.scroll.add_css_class("jwm-storage-list");
    panel.body.append(&list.scroll);
    let empty = gtk::Label::new(None);
    empty.set_vexpand(true);
    empty.set_visible(false);
    panel.body.append(&empty);
    list.connect_selected({
        let weak = Rc::downgrade(panel);
        let report = report.clone();
        let enter = enter.downgrade();
        move |key| {
            if let Some(panel) = weak.upgrade() {
                let item = key.map(|i| report.children[i as usize].location(&report.root));
                if let Some(enter) = enter.upgrade() {
                    enter.set_sensitive(
                        item.as_ref()
                            .is_some_and(|item| item.kind == FileKind::Directory),
                    );
                }
                panel.select(item);
            }
        }
    });
    let activate = {
        let weak = Rc::downgrade(panel);
        let report = report.clone();
        move |key: u32| {
            if let Some(panel) = weak.upgrade() {
                let item = report.children[key as usize].location(&report.root);
                if item.kind == FileKind::Directory {
                    panel.descend(Root {
                        path: item.root.join(&item.relative),
                        identity: item.item,
                    });
                } else {
                    panel.select(Some(item));
                    panel.reveal_selected();
                }
            }
        }
    };
    list.connect_activate(activate.clone());
    enter.connect_clicked({
        let list = list.clone();
        move |_| {
            if let Some(key) = list.selected() {
                activate(key);
            }
        }
    });
    logical.connect_toggled({
        let weak = Rc::downgrade(panel);
        move |_| {
            if let Some(panel) = weak.upgrade() {
                panel.refilter();
            }
        }
    });
    select.connect_selected_notify({
        let weak = Rc::downgrade(panel);
        move |_| {
            if let Some(panel) = weak.upgrade() {
                panel.refilter();
            }
        }
    });
    panel.on_filter(move |panel, query| {
        let next = Mode {
            logical: logical.is_active(),
            category: select
                .selected()
                .checked_sub(1)
                .and_then(|i| SpaceCategory::ALL.get(i as usize).copied()),
        };
        panel.mode.set(next);
        distribution(panel, &report, next, &chart, &labels);
        let report = report.clone();
        let list = list.clone();
        let empty = empty.clone();
        let mode = mode.clone();
        let total = report.children.len();
        let returning = panel.returning_from.borrow().clone();
        panel.project(
            move |cancel| {
                let keys = report.ranked(next, &query, cancel);
                let previous = returning.and_then(|folder| {
                    keys.iter().copied().find(|&key| {
                        let child = &report.children[key as usize];
                        child.identity == folder.identity
                            && Some(child.name.as_os_str()) == folder.path.file_name()
                    })
                });
                (keys, previous)
            },
            move |panel, (keys, previous)| {
                panel.returning_from.take();
                mode.set(next);
                panel.count.set_text(&format!("{} / {}", keys.len(), total));
                empty.set_text(if total == 0 {
                    lang.text("没有可统计的文件或文件夹", "No files or folders to measure")
                } else {
                    lang.text("没有符合条件的项目", "No matching items")
                });
                empty.set_visible(keys.is_empty());
                list.scroll.set_visible(!keys.is_empty());
                list.replace(keys, previous.or_else(|| list.selected()));
            },
        );
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        fs,
        os::unix::fs::symlink,
        time::{SystemTime, UNIX_EPOCH},
    };

    #[test]
    fn analyzes_sizes_categories_ignores_symlinks_and_dedups_hardlinks() {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("jwm-space-test-{nonce}"));
        fs::create_dir_all(dir.join("sub")).unwrap();
        fs::write(dir.join("code.rs"), vec![b'a'; 100]).unwrap();
        fs::write(dir.join("sub/pic.png"), vec![b'b'; 300]).unwrap();
        fs::hard_link(dir.join("sub/pic.png"), dir.join("sub/pic_link.png")).unwrap();
        symlink(dir.join("sub/pic.png"), dir.join("sym.png")).unwrap();
        let sparse = fs::File::create(dir.join("sparse.txt")).unwrap();
        sparse.set_len(1 << 30).unwrap();
        let root = Root {
            path: dir.clone(),
            identity: jwm_file_core::DirectoryHandle::open(&dir)
                .unwrap()
                .identity(),
        };
        let progress = Arc::new(std::sync::Mutex::new(Progress::Entries(0)));
        let cancel = Cancellation::default();
        let report = analyze_directory(root, &cancel, &progress).unwrap();
        assert_eq!(report.total.bytes.logical, 400 + (1 << 30));
        assert!(report.total.bytes.allocated < report.total.bytes.logical);
        assert_eq!(report.total.files, 4);
        assert_eq!(report.dirs, 1);
        assert_eq!(
            report.categories[SpaceCategory::Images.index()]
                .bytes
                .logical,
            300
        );
        assert_eq!(
            report.categories[SpaceCategory::Code.index()].bytes.logical,
            100
        );
        let mode = Mode {
            logical: true,
            category: None,
        };
        let ranking = report.ranked(mode, "", &cancel);
        let row = |index: u32| &report.children[index as usize];
        assert_eq!(row(ranking[0]).name, "sparse.txt");
        assert_eq!(row(ranking[1]).name, "sub");
        assert_eq!(row(ranking[1]).total.bytes.logical, 300);
        assert_eq!(row(ranking[2]).name, "code.rs");
        let images = Mode {
            logical: false,
            category: Some(SpaceCategory::Images),
        };
        assert_eq!(report.ranked(images, "", &cancel), [ranking[1]]);
        assert_eq!(report.ranked(mode, ".rs", &cancel), [ranking[2]]);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn category_edges_fill_the_available_width_without_inflating_small_shares() {
        assert_eq!(edges([1, 0, 1, 0, 1, 997], 500), [1, 1, 1, 1, 2, 500]);
        assert_eq!(edges([0; 6], 725), [0; 6]);
        assert_eq!(edges([1, 1, 1, 1, 1, 1], 11), [2, 4, 6, 7, 9, 11]);
    }
}

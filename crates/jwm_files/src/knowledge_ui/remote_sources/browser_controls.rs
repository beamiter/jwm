//! Controls and bounded directory snapshots for a saved SFTP browser.

use super::{RemoteEntry, RemoteEntryKind, RemoteLocation, search};
use gtk4::{self as gtk, prelude::*};
use std::{
    collections::{BTreeSet, VecDeque},
    ffi::OsString,
    path::{Path, PathBuf},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

const MAX_CACHED_DIRECTORIES: usize = 16;
const MAX_CACHED_ENTRIES: usize = 20_000;

pub(super) struct Controls {
    page: gtk::Box,
    pub(super) path: gtk::Entry,
    pub(super) kind: gtk::ComboBoxText,
    pub(super) order: gtk::ComboBoxText,
    pub(super) age: gtk::ComboBoxText,
}

impl Controls {
    pub(super) fn new() -> Self {
        let page = gtk::Box::new(gtk::Orientation::Vertical, 5);
        page.set_widget_name("jwm-knowledge-remote-browser-controls");
        let path = gtk::Entry::builder()
            .hexpand(true)
            .width_chars(12)
            .placeholder_text("当前目录路径，按 Enter 打开…")
            .build();
        path.set_widget_name("jwm-knowledge-remote-folder-path");
        path.set_tooltip_text(Some(
            "输入相对当前目录的路径或来源内的绝对路径。当前列表仅显示该目录直接项目。",
        ));
        crate::browser_chrome::accessible_text(&path, "SSH 当前文件夹路径", None);
        page.append(&path);
        let row = gtk::FlowBox::builder()
            .selection_mode(gtk::SelectionMode::None)
            .max_children_per_line(3)
            .column_spacing(5)
            .row_spacing(4)
            .build();
        let kind = gtk::ComboBoxText::new();
        kind.set_widget_name("jwm-knowledge-remote-browser-kind");
        crate::browser_chrome::accessible_text(&kind, "SSH 文件类型", None);
        for (id, label) in [
            ("all", "全部类型"),
            ("document", "文档与报告"),
            ("html", "HTML 报告"),
            ("canvas", "Canvas / TSX"),
            ("markdown", "Markdown"),
            ("text", "文本"),
            ("pdf", "PDF"),
            ("code", "代码与配置"),
            ("log", "日志"),
            ("table", "表格"),
            ("image", "图片"),
            ("video", "视频"),
            ("audio", "音频"),
        ] {
            kind.append(Some(id), label);
        }
        kind.set_active_id(Some("all"));
        let order = gtk::ComboBoxText::new();
        order.set_widget_name("jwm-knowledge-remote-browser-sort");
        crate::browser_chrome::accessible_text(&order, "SSH 文件排序", None);
        for (id, label) in [
            ("recent", "最近修改"),
            ("oldest", "最早修改"),
            ("name", "按文件名"),
            ("size", "文件大小"),
        ] {
            order.append(Some(id), label);
        }
        order.set_active_id(Some("recent"));
        let age = gtk::ComboBoxText::new();
        age.set_widget_name("jwm-knowledge-remote-browser-time");
        crate::browser_chrome::accessible_text(&age, "SSH 修改时间范围", None);
        for (id, label) in [
            ("0", "全部时间"),
            ("1", "24 小时内"),
            ("7", "近 7 天"),
            ("30", "近 30 天"),
        ] {
            age.append(Some(id), label);
        }
        age.set_active_id(Some("0"));
        row.insert(&kind, -1);
        row.insert(&order, -1);
        row.insert(&age, -1);
        page.append(&row);
        Self {
            page,
            path,
            kind,
            order,
            age,
        }
    }

    pub(super) fn widget(&self) -> &gtk::Box {
        &self.page
    }

    pub(super) fn location(&self, location: &RemoteLocation) {
        self.path.set_text(&location.uri());
    }

    pub(super) fn matches(&self, entry: &RemoteEntry, now: SystemTime) -> bool {
        if entry.kind == RemoteEntryKind::Directory {
            return true;
        }
        let kind = self
            .kind
            .active_id()
            .map_or_else(|| "all".into(), |kind| kind.to_string());
        let days = self
            .age
            .active_id()
            .and_then(|age| age.parse::<u64>().ok())
            .unwrap_or(0);
        let in_time = days == 0
            || entry.modified.is_some_and(|modified| {
                now.duration_since(modified).unwrap_or_default()
                    <= Duration::from_secs(days * 86_400)
            });
        in_time && search::kind_matches(&kind, Path::new(&entry.name))
    }

    pub(super) fn sort(&self, entries: &[RemoteEntry], matches: &mut [usize]) {
        let order = self.order.active_id();
        matches.sort_by(|&a, &b| {
            let a = &entries[a];
            let b = &entries[b];
            let directory =
                (a.kind != RemoteEntryKind::Directory).cmp(&(b.kind != RemoteEntryKind::Directory));
            let sort = match order.as_deref() {
                Some("recent") => b
                    .modified
                    .unwrap_or(UNIX_EPOCH)
                    .cmp(&a.modified.unwrap_or(UNIX_EPOCH)),
                Some("oldest") => a
                    .modified
                    .unwrap_or(UNIX_EPOCH)
                    .cmp(&b.modified.unwrap_or(UNIX_EPOCH)),
                Some("size") => b.size.unwrap_or(0).cmp(&a.size.unwrap_or(0)),
                _ => std::cmp::Ordering::Equal,
            };
            directory
                .then(sort)
                .then_with(|| {
                    a.name
                        .to_ascii_lowercase()
                        .cmp(&b.name.to_ascii_lowercase())
                })
                .then_with(|| a.name.cmp(&b.name))
        });
    }
}

#[derive(Clone)]
pub(super) struct Listing {
    pub(super) root: RemoteLocation,
    pub(super) directory: RemoteLocation,
    pub(super) entries: Vec<RemoteEntry>,
    pub(super) tracked: BTreeSet<OsString>,
    pub(super) git_partial: bool,
    pub(super) partial: bool,
}

#[derive(Default)]
pub(super) struct Cache {
    directories: VecDeque<Listing>,
    entries: usize,
}

impl Cache {
    pub(super) fn insert(&mut self, mut listing: Listing) {
        if listing.entries.len() > MAX_CACHED_ENTRIES {
            listing.entries.truncate(MAX_CACHED_ENTRIES);
            listing.partial = true;
            let names = listing
                .entries
                .iter()
                .map(|entry| entry.name.clone())
                .collect::<BTreeSet<_>>();
            listing.tracked.retain(|name| names.contains(name));
        }
        if let Some(index) = self
            .directories
            .iter()
            .position(|item| item.root == listing.root && item.directory == listing.directory)
        {
            self.entries -= self
                .directories
                .remove(index)
                .expect("cached directory exists")
                .entries
                .len();
        }
        self.entries += listing.entries.len();
        self.directories.push_back(listing);
        while self.directories.len() > MAX_CACHED_DIRECTORIES || self.entries > MAX_CACHED_ENTRIES {
            if let Some(old) = self.directories.pop_front() {
                self.entries -= old.entries.len();
            }
        }
    }

    pub(super) fn get(&self, root: &RemoteLocation, directory: &RemoteLocation) -> Option<Listing> {
        self.directories
            .iter()
            .find(|item| &item.root == root && &item.directory == directory)
            .cloned()
    }

    pub(super) fn retain_roots(&mut self, roots: &[String]) {
        self.directories
            .retain(|item| roots.contains(&item.root.uri()));
        self.entries = self.directories.iter().map(|item| item.entries.len()).sum();
    }
}

pub(super) fn resolve(
    current: &RemoteLocation,
    root: &RemoteLocation,
    text: &str,
) -> Result<RemoteLocation, &'static str> {
    let target = match RemoteLocation::parse(text.trim()) {
        Some(target) => target?,
        None => current.resolve_path(text.trim())?,
    };
    if !super::within(root, &target) {
        return Err("目录不在当前 SSH 来源内。");
    }
    Ok(target)
}

pub(super) fn relative(current: &RemoteLocation, root: &RemoteLocation) -> Option<PathBuf> {
    let (
        RemoteLocation::Sftp { server, path },
        RemoteLocation::Sftp {
            server: root_server,
            path: root_path,
        },
    ) = (current, root)
    else {
        return None;
    };
    (server == root_server)
        .then(|| path.strip_prefix(root_path).ok().map(Path::to_path_buf))
        .flatten()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cache_and_directory_paths_stay_with_the_exact_root() {
        let root = super::super::parse_root("sftp://user@example.test/reports").unwrap();
        let nested = root.child(std::ffi::OsStr::new("nested")).unwrap();
        assert_eq!(resolve(&root, &root, "nested").unwrap(), nested);
        assert_eq!(resolve(&nested, &root, "..").unwrap(), root);
        assert!(resolve(&root, &root, "..").is_err());
        let other = super::super::parse_root("sftp://other@example.test/reports").unwrap();
        let mut cache = Cache::default();
        cache.insert(Listing {
            root: root.clone(),
            directory: nested.clone(),
            entries: vec![],
            tracked: BTreeSet::new(),
            git_partial: false,
            partial: false,
        });
        assert!(cache.get(&root, &nested).is_some());
        assert!(cache.get(&other, &nested).is_none());
        cache.retain_roots(&[]);
        assert!(cache.get(&root, &nested).is_none());
    }
}

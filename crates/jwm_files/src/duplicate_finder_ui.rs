//! Read-only duplicate discovery (Alt+D). Size and end samples only narrow
//! the candidates. Every reported copy has a complete verified digest.
use crate::{
    IndexedReveal,
    row_model::FileIcon,
    storage_tools::{
        Language, Panel, Progress, ProgressSlot, Root, Summary, icon_button, single_line,
    },
    transfer_progress::format_bytes,
};
use gtk4::{self as gtk, prelude::*};
use jwm_content_ui::results::ResultList;
use jwm_file_core::{
    Cancellation, ChecksumError, ContentSample, FileDigest, FileIdentity, FileKind, ListError,
    WalkOptions, check_index_root, display_contains, display_native_name, visit_local_index,
};
use std::{
    cell::{Cell, RefCell},
    collections::{HashMap, HashSet},
    path::PathBuf,
    rc::Rc,
    sync::Arc,
};

const MAX_SCAN_FILES: usize = 100_000;
const MAX_PATH_BYTES: usize = 64 * 1024 * 1024;
const OPTIONS: WalkOptions = WalkOptions {
    entries: 160_000,
    directories: 16_384,
    depth: 48,
    show_hidden: true,
};

struct Member {
    relative: PathBuf,
    parent: FileIdentity,
    item: FileIdentity,
}

impl Member {
    fn location(&self, root: &Root) -> IndexedReveal {
        IndexedReveal {
            root: root.path.clone(),
            root_identity: root.identity,
            relative: self.relative.clone(),
            parent: self.parent,
            item: self.item,
            kind: FileKind::Regular,
        }
    }
}

struct DuplicateGroup {
    sha256_hex: String,
    bytes: u64,
    members: Vec<Member>,
}

impl DuplicateGroup {
    fn extra_bytes(&self) -> u64 {
        self.bytes
            .saturating_mul(self.members.len().saturating_sub(1) as u64)
    }
}

pub(super) struct DuplicateReport {
    pub summary: Summary,
    root: Root,
    groups: Vec<DuplicateGroup>,
}

impl DuplicateReport {
    fn total_extra_bytes(&self) -> u64 {
        self.groups
            .iter()
            .fold(0u64, |sum, group| sum.saturating_add(group.extra_bytes()))
    }

    fn duplicate_copies(&self) -> usize {
        self.groups
            .iter()
            .map(|g| g.members.len().saturating_sub(1))
            .sum()
    }

    // Keep every copy visible for comparison when a single path matches.
    // Highlight that path without making GTK scan the whole group.
    fn matching(&self, query: &str, cancel: &Cancellation) -> (Vec<u32>, Vec<Option<u32>>) {
        let mut keys = Vec::new();
        let mut preferred = vec![None; self.groups.len()];
        // A common one-letter filename query such as "a" must not match
        // nearly every group because the letter occurs in its checksum.
        let digest = query.len() >= 8 && query.bytes().all(|c| c.is_ascii_hexdigit());
        for (i, group) in self.groups.iter().enumerate() {
            if cancel.check().is_err() {
                break;
            }
            if query.is_empty() || (digest && group.sha256_hex.contains(query)) {
                keys.push(i as u32);
            } else {
                for (j, item) in group.members.iter().enumerate() {
                    if cancel.check().is_err() {
                        break;
                    }
                    let name = display_native_name(item.relative.as_os_str());
                    if display_contains(&name.to_lowercase(), query) {
                        keys.push(i as u32);
                        preferred[i] = Some(j as u32);
                        break;
                    }
                }
            }
        }
        (keys, preferred)
    }
}

pub(super) fn find_duplicates(
    root: Root,
    cancel: &Cancellation,
    progress: &ProgressSlot,
) -> Result<DuplicateReport, ListError> {
    let mut by_size = HashMap::<u64, Vec<Member>>::new();
    let mut inodes = HashSet::new();
    let mut seen = 0usize;
    let mut path_budget = MAX_PATH_BYTES;
    let mut limited = false;
    let walk = visit_local_index(&root.path, root.identity, OPTIONS, cancel, |entry| {
        seen += 1;
        if seen.is_multiple_of(128) {
            Progress::Entries(seen).publish(progress);
        }
        if entry.kind != FileKind::Regular {
            return;
        }
        let Some(bytes) = entry.bytes.filter(|size| *size > 0) else {
            return;
        };
        if inodes.contains(&entry.identity) {
            return;
        }
        let cost = entry.relative.as_os_str().len();
        if cost > path_budget || inodes.len() >= MAX_SCAN_FILES {
            limited = true;
            return;
        }
        path_budget -= cost;
        inodes.insert(entry.identity);
        by_size.entry(bytes).or_default().push(Member {
            relative: entry.relative.to_owned(),
            parent: entry.parent_identity,
            item: entry.identity,
        });
    })?;
    drop(inodes);
    by_size.retain(|_, items| items.len() > 1);
    let count = by_size.values().map(Vec::len).sum();
    let mut checked = 0usize;
    let mut skipped = walk.skipped as u64;
    let mut groups = Vec::new();
    let mut full_reads = 0usize;
    for (bytes, items) in by_size {
        let mut verify = HashMap::<[u8; 32], Vec<Member>>::new();
        let mut complete = HashMap::<[u8; 32], Vec<Member>>::new();
        for member in items {
            cancel.check()?;
            if checked.is_multiple_of(64) {
                Progress::Samples(checked, count).publish(progress);
            }
            checked += 1;
            match member.location(&root).sample_content(bytes, cancel) {
                Ok(ContentSample::Complete(digest)) => {
                    complete.entry(digest.sha256).or_default().push(member)
                }
                Ok(ContentSample::Edges(sample)) => verify.entry(sample).or_default().push(member),
                Err(ChecksumError::Cancelled) => return Err(ListError::Cancelled),
                Err(_) => skipped += 1,
            }
        }
        for bucket in verify.into_values().filter(|bucket| bucket.len() >= 2) {
            for member in bucket {
                cancel.check()?;
                full_reads += 1;
                let report = |done| {
                    Progress::Digest {
                        file: full_reads,
                        done,
                        bytes,
                    }
                    .publish(progress);
                };
                report(0);
                match member
                    .location(&root)
                    .content_sha256_with_progress(bytes, cancel, report)
                {
                    Ok(digest) => complete.entry(digest.sha256).or_default().push(member),
                    Err(ChecksumError::Cancelled) => return Err(ListError::Cancelled),
                    Err(_) => skipped += 1,
                }
            }
        }
        for (sha256, mut members) in complete {
            if members.len() >= 2 {
                members.sort_unstable_by(|a, b| a.relative.cmp(&b.relative));
                groups.push(DuplicateGroup {
                    sha256_hex: FileDigest { sha256, bytes }.hex(),
                    bytes,
                    members,
                });
            }
        }
    }
    cancel.check()?;
    check_index_root(&root.path, root.identity)?;
    groups.sort_unstable_by(|a, b| {
        b.extra_bytes()
            .cmp(&a.extra_bytes())
            .then_with(|| b.bytes.cmp(&a.bytes))
            .then_with(|| a.members[0].relative.cmp(&b.members[0].relative))
    });
    cancel.check()?;
    Ok(DuplicateReport {
        root,
        groups,
        summary: Summary {
            observed: walk.observed_names as u64,
            skipped,
            excluded_mounts: walk.excluded_mounts as u64,
            incomplete: walk.incomplete || limited || skipped > 0,
            limited: walk.limit_reached || limited,
        },
    })
}

fn group_row(report: Arc<DuplicateReport>, lang: Language) -> (gtk::Box, impl Fn(u32)) {
    let row = gtk::Box::new(gtk::Orientation::Vertical, 3);
    row.add_css_class("jwm-space-row");
    let title = single_line();
    title.add_css_class("heading");
    let data = single_line();
    data.add_css_class("jwm-numeric");
    row.append(&title);
    row.append(&data);
    (row, move |key| {
        let group = &report.groups[key as usize];
        let count = group.members.len();
        let size = format_bytes(group.bytes);
        let extra = format_bytes(group.extra_bytes());
        let index = key + 1;
        let file = group.members[0].relative.file_name().unwrap_or_default();
        let label = format!("#{index} · {}", display_native_name(file));
        title.set_text(&label);
        title.set_tooltip_text(Some(&label));
        let info = match lang {
            Language::Chinese => format!("{count} × {size} · 重复 {extra}"),
            Language::English => format!("{count} × {size} · {extra} extra"),
        };
        data.set_text(&info);
        data.set_tooltip_text(Some(&info));
    })
}

fn member_row(
    report: Arc<DuplicateReport>,
    group: Rc<Cell<Option<u32>>>,
) -> (gtk::Box, impl Fn(u32)) {
    let row = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    row.add_css_class("jwm-space-row");
    let icon = gtk::Image::new();
    icon.set_pixel_size(20);
    row.append(&icon);
    let labels = gtk::Box::new(gtk::Orientation::Vertical, 3);
    let name = single_line();
    let parent = single_line();
    parent.add_css_class("dim-label");
    labels.append(&name);
    labels.append(&parent);
    row.append(&labels);
    (row, move |key| {
        let Some(index) = group.get() else {
            return;
        };
        let item = &report.groups[index as usize].members[key as usize];
        let path = &item.relative;
        let file = path.file_name().unwrap_or_default();
        FileIcon::for_entry(FileKind::Regular, file).apply(&icon);
        name.set_text(&display_native_name(file));
        let folder = path
            .parent()
            .filter(|dir| !dir.as_os_str().is_empty())
            .map_or_else(
                || display_native_name(report.root.path.as_os_str()),
                |dir| display_native_name(dir.as_os_str()),
            );
        parent.set_text(&folder);
        let full = display_native_name(report.root.path.join(path).as_os_str());
        name.set_tooltip_text(Some(&full));
        parent.set_tooltip_text(Some(&full));
    })
}

pub(super) fn present(panel: &Rc<Panel>, data: DuplicateReport) {
    let report = Arc::new(data);
    let lang = panel.lang;
    for (label, text) in panel.metrics.iter().zip([
        report.groups.len().to_string(),
        report.duplicate_copies().to_string(),
        format_bytes(report.total_extra_bytes()).to_string(),
    ]) {
        label.set_text(&text);
    }

    let groups = ResultList::new(lang.text("重复文件组", "Duplicate groups"), {
        let report = report.clone();
        move || group_row(report.clone(), lang)
    });
    groups.view.set_widget_name("jwm-files-dup-items");
    groups.scroll.add_css_class("jwm-storage-list");
    let active = Rc::new(Cell::new(None));
    let members = ResultList::new(
        lang.text("组内全部副本", "All copies in this group"),
        {
            let report = report.clone();
            let active = active.clone();
            move || member_row(report.clone(), active.clone())
        },
    );
    members.view.set_widget_name("jwm-files-dup-members");
    members.scroll.add_css_class("jwm-storage-list");
    let preferred = Rc::new(RefCell::new(Vec::<Option<u32>>::new()));
    let details = gtk::Box::new(gtk::Orientation::Vertical, 6);
    details.set_margin_start(6);
    groups.scroll.set_margin_end(6);
    let heading = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    let hash = single_line();
    hash.add_css_class("jwm-numeric");
    hash.set_widget_name("jwm-dup-digest");
    let copy_hash = icon_button(
        "edit-copy-symbolic",
        lang.text("复制 SHA-256", "Copy SHA-256"),
    );
    copy_hash.set_widget_name("jwm-dup-copy-digest");
    copy_hash.connect_clicked({
        let weak = Rc::downgrade(panel);
        let report = report.clone();
        let active = active.clone();
        move |button| {
            if let (Some(key), Some(panel)) = (active.get(), weak.upgrade()) {
                button
                    .clipboard()
                    .set_text(&report.groups[key as usize].sha256_hex);
                panel.message(lang.text("已复制 SHA-256", "SHA-256 copied"));
            }
        }
    });
    heading.append(&hash);
    heading.append(&copy_hash);
    details.append(&heading);
    details.append(&members.scroll);
    let split = gtk::Paned::builder()
        .orientation(gtk::Orientation::Horizontal)
        .start_child(&groups.scroll)
        .end_child(&details)
        .position(260)
        .wide_handle(true)
        .vexpand(true)
        .build();
    panel.body.append(&split);
    let empty = gtk::Label::new(None);
    empty.set_wrap(true);
    empty.set_vexpand(true);
    empty.set_visible(false);
    panel.body.append(&empty);
    members.connect_selected({
        let weak = Rc::downgrade(panel);
        let report = report.clone();
        let active = active.clone();
        move |key| {
            if let Some(panel) = weak.upgrade() {
                let item = active.get().zip(key).map(|(i, j)| {
                    report.groups[i as usize].members[j as usize].location(&report.root)
                });
                panel.select(item);
            }
        }
    });
    members.connect_activate({
        let weak = Rc::downgrade(panel);
        let report = report.clone();
        let active = active.clone();
        move |key| {
            if let (Some(panel), Some(i)) = (weak.upgrade(), active.get()) {
                panel.select(Some(
                    report.groups[i as usize].members[key as usize].location(&report.root),
                ));
                panel.reveal_selected();
            }
        }
    });
    groups.connect_activate({
        let view = members.view.downgrade();
        move |_| {
            if let Some(view) = view.upgrade() {
                view.grab_focus();
            }
        }
    });
    groups.connect_selected({
        let report = report.clone();
        let preferred = preferred.clone();
        move |key| {
            let previous = active.replace(key);
            if let Some(i) = key {
                let group = &report.groups[i as usize];
                hash.set_text(&format!("SHA-256 · {}", group.sha256_hex));
                hash.set_tooltip_text(Some(&group.sha256_hex));
                let matched = preferred.borrow()[i as usize];
                let retained = members.selected().filter(|_| previous == key);
                members.replace(
                    (0..group.members.len() as u32).collect(),
                    matched.or(retained),
                );
            } else {
                members.replace(Vec::new(), None);
                hash.set_text("");
                hash.set_tooltip_text(None);
            }
            copy_hash.set_sensitive(key.is_some());
        }
    });
    panel.on_filter(move |panel, query| {
        let total = report.groups.len();
        let partial = report.summary.incomplete;
        let report = report.clone();
        let groups = groups.clone();
        let preferred = preferred.clone();
        let split = split.clone();
        let empty = empty.clone();
        panel.project(
            move |cancel| report.matching(&query, cancel),
            move |panel, (keys, paths)| {
                preferred.replace(paths);
                panel.count.set_text(&format!("{} / {}", keys.len(), total));
                empty.set_text(if total != 0 {
                    lang.text("没有匹配的路径或摘要", "No matching path or checksum")
                } else if partial {
                    lang.text(
                        "已核验的文件中未发现重复内容。部分项目未能检查。",
                        "No matches among verified files. Some items could not be checked.",
                    )
                } else {
                    lang.text("未发现重复的非空文件", "No duplicate nonempty files")
                });
                empty.set_visible(keys.is_empty());
                split.set_visible(!keys.is_empty());
                groups.replace(keys, groups.selected());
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
        sync::Mutex,
        time::{SystemTime, UNIX_EPOCH},
    };

    #[test]
    fn finds_true_duplicates_and_ignores_hardlinks_symlinks_and_unique_content() {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("jwm-dup-test-{nonce}"));
        fs::create_dir_all(dir.join("sub")).unwrap();
        let payload = b"identical-duplicate-content-1234567890";
        fs::write(dir.join("a.txt"), payload).unwrap();
        fs::write(dir.join("sub/b.txt"), payload).unwrap();
        fs::write(dir.join("c.txt"), b"different-duplicate-content-1234567890").unwrap();
        fs::hard_link(dir.join("a.txt"), dir.join("a_hardlink.txt")).unwrap();
        symlink(dir.join("a.txt"), dir.join("a_symlink.txt")).unwrap();
        fs::write(dir.join("empty-a"), []).unwrap();
        fs::write(dir.join("empty-b"), []).unwrap();

        // Identical sample bytes, different middle. Only a complete
        // content check can distinguish these.
        let mut bytes = vec![1; 10_000];
        fs::write(dir.join("large-a"), &bytes).unwrap();
        fs::write(dir.join("large-b"), &bytes).unwrap();
        bytes[5000] = 2;
        fs::write(dir.join("large-c"), &bytes).unwrap();
        let root = Root {
            path: dir.clone(),
            identity: jwm_file_core::DirectoryHandle::open(&dir)
                .unwrap()
                .identity(),
        };
        let progress = Arc::new(Mutex::new(Progress::Entries(0)));
        let cancel = Cancellation::default();
        let report = find_duplicates(root.clone(), &cancel, &progress).unwrap();
        assert_eq!(report.groups.len(), 2);
        assert_eq!(report.groups[0].members.len(), 2);
        assert_eq!(report.groups[1].members.len(), 2);
        assert_eq!(report.groups[1].bytes, payload.len() as u64);
        assert_eq!(report.total_extra_bytes(), payload.len() as u64 + 10_000);
        assert_eq!(
            report.matching("sub/b", &cancel),
            (vec![1], vec![None, Some(1)])
        );
        let digest = &report.groups[0].sha256_hex;
        assert_eq!(report.matching(&digest[12..20], &cancel).0, [0]);
        let short = digest.chars().find(char::is_ascii_digit).unwrap();
        assert!(report.matching(&short.to_string(), &cancel).0.is_empty());
        assert!(!report.summary.incomplete);
        cancel.cancel();
        assert!(matches!(
            find_duplicates(root, &cancel, &progress),
            Err(ListError::Cancelled)
        ));
        fs::remove_dir_all(&dir).unwrap();
    }
}
